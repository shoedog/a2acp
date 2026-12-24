// main.rs — A2A Bridge v3b composition root (spec §7/§8, Task 12).
//
// Wires all port implementations together into a runnable binary:
//   AlwaysGrant (auth) -> SkillRoute (route) -> Registry -> AcpBackend (backend)
//   AutoPolicy (policy) | SqliteStore (store) | PeerDelegation or StubDelegation (delegation)
//
// The agent registry is driven by a `FileConfigSource` over `a2a-bridge.toml`:
// the initial `load()` is the desired state `Registry::new` VALIDATES (boot fails
// loud on bad config, spec §7), and a detached reconcile loop applies every
// subsequent `watch()` snapshot so on-disk edits hot-reload the live registry.
//
// Server listens on cfg.server.addr (default 127.0.0.1:8080).
//
// Subcommands:
//   a2a-bridge                                           — serve (./a2a-bridge.toml)
//   a2a-bridge serve [--config <path>]                   — serve an explicit config
//   a2a-bridge init [--dir <p>] [--agents ..] [--force]  — scaffold a config + prompts
//   a2a-bridge run-workflow <id> --input <file>
//             [--out <file>] [--config <path>]           — run a workflow offline
//   a2a-bridge run-batch <workflow> --manifest <file>    — submit a workflow batch to serve
//   a2a-bridge batch status|list|cancel                  — inspect/cancel serve-side batches
//   a2a-bridge submit <skill> --input <file> [--url <url>]
//                                                        — submit a detached task
//   a2a-bridge task get <id> [--url <url>]               — get task by id
//   a2a-bridge task list [--limit <n>] [--url <url>]     — list tasks
//   a2a-bridge task cancel <id> [--url <url>]            — cancel task by id
//   a2a-bridge task watch <id> [--from <seq>] [--url <url>]
//                                                        — stream a task's progress (SSE)
//   a2a-bridge task-spec schema|template|input           — inspect/validate typed task-spec inputs
//   a2a-bridge validate --config <path>                  — validate config, workflows, and prompt refs
//   a2a-bridge smoke --agent <id> --config <path>
//             --acknowledge-billable                    — run one bounded fixed PONG probe
//   a2a-bridge fallback-plan --from <artifact> --host-agent <id>
//             --config <path> --trusted-session-cwd <repo>
//                                                       — emit a local-only host fallback plan

#[path = "acp/attested_wrapper.rs"]
mod attested_wrapper;
mod catalog_probe;
mod compatibility;
mod compatibility_process_group;
mod compatibility_resolution;
mod compatibility_schedule;
mod compatibility_schedule_admission;
mod compatibility_schedule_authority;
mod compatibility_schedule_evidence;
mod compatibility_schedule_ledger;
mod compatibility_schedule_outbox;
mod compatibility_schedule_preflight;
mod compatibility_schedule_retention;
mod compatibility_schedule_schema;
mod compatibility_schedule_state;
mod compatibility_schedule_status;
mod compatibility_schedule_supervisor;
mod compatibility_schedule_transaction;
mod config;
mod containers;
mod doctor;
mod fallback_plan;
mod governance_config;
mod governance_output;
mod heartbeat;
mod local_file;
mod local_workflow_accounting;
mod provider_refresh;
mod route;
mod slice;
mod smoke;
mod storage_reap;
mod storage_reap_clones;
mod storage_report;
mod storage_verify_cache;
mod usage;

pub(crate) use bridge_controller::{
    implement, implement_resume, merge, resilient, review, turn, tweak, verify,
};

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bridge_a2a_inbound::server::InboundServer;
use bridge_a2a_outbound::{
    A2aClient, ClientError, PeerDelegation, SendOpts, StreamingReply, StubDelegation, TaskIdMode,
};
use bridge_core::domain::AgentEntry;
use bridge_core::error::BridgeError;
use bridge_core::permission::PermissionRegistry;
use bridge_core::ports::{AgentBackend, AgentRegistry, ConfigSource, DelegationPort, PolicyEngine};
use bridge_policy::{
    auth::AlwaysGrant,
    permission::{AutoPolicy, DeferPolicy},
};
use bridge_registry::registry::{BoundObservedSpawnFn, Registry, SpawnFn};
use bridge_store::sqlite::SqliteStore;
use config::{FileConfigSource, RegistryConfig, ServerConfig};
use route::SkillRoute;

#[cfg(all(test, unix))]
#[path = "../tests/accounting/implement_support.rs"]
mod implement_accounting_support;

/// Path of the on-disk registry config the bridge watches + hot-reloads.
const CONFIG_PATH: &str = "a2a-bridge.toml";
const DEFAULT_ARTIFACT_ALLOWLIST_PATH: &str = ".github/workflow-artifact-allowlist.txt";
const DISPOSABLE_ARTIFACT_DEST: &str = "/tmp (or /private/tmp on macOS)";

#[cfg(test)]
pub(crate) fn history_route_witness(surface: &str, writer: &str) {
    use std::io::Write as _;

    let Some(path) = std::env::var_os("A2A_BRIDGE_TEST_HISTORY_ROUTE_WITNESS") else {
        return;
    };
    let expected = match (surface, writer) {
        ("Offline", "SelectedConcurrent")
        | ("Offline", "ConfiguredShared")
        | ("Smoke", "SelectedConcurrent")
        | ("Smoke", "ConfiguredShared")
        | ("Mcp", "SelectedLifetime")
        | ("Mcp", "ConfiguredShared")
        | ("Serve", "SelectedLifetime")
        | ("Serve", "ConfiguredShared") => format!("{surface} -> {writer}\n"),
        other => panic!("invalid history-route witness value: {other:?}"),
    };
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .expect("create one-shot history-route witness");
    output
        .write_all(expected.as_bytes())
        .expect("write one-shot history-route witness");
    output
        .sync_all()
        .expect("sync one-shot history-route witness");
    std::process::exit(0);
}

fn effort_to_string(effort: &bridge_core::domain::Effort) -> String {
    match effort {
        bridge_core::domain::Effort::Minimal => "minimal".to_string(),
        bridge_core::domain::Effort::Low => "low".to_string(),
        bridge_core::domain::Effort::Medium => "medium".to_string(),
        bridge_core::domain::Effort::High => "high".to_string(),
        bridge_core::domain::Effort::Xhigh => "xhigh".to_string(),
        bridge_core::domain::Effort::Max => "max".to_string(),
    }
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type WorkflowHistorySelection = Result<
    Arc<dyn bridge_core::workflow_history::WorkflowHistoryStore>,
    bridge_core::workflow_history::LedgerUnavailableReason,
>;
type McpStores = (
    Arc<dyn bridge_core::ports::SessionStore>,
    Arc<dyn bridge_core::task_store::TaskStore>,
    WorkflowHistorySelection,
);

/// Top-level usage, printed by `a2a-bridge help|--help|-h`. The detailed flags live in each subcommand's
/// `--help`; the copy-paste quickstart lives in `AGENTS.md`.
const TOP_USAGE: &str = "\
a2a-bridge — A2A↔ACP bridge + multi-agent workflow runner

USAGE:
  a2a-bridge <subcommand> [options]      (bare `a2a-bridge` or `serve` runs the A2A server)

SUBCOMMANDS:
  run-workflow <id>   Run a workflow against a repo (design | code-review | spec-review | plan-review | …).
                      --input <file> --session-cwd <repo> [--config <f>] [--out <f>] [--strict-brief]
  usage               Report locally persisted usage accounting (offline only).
  workflow-stats      Read workflow history or pin/unpin one incident attempt.
                      [get|pin|unpin <attempt-id>] [--config <f> | --store <db>] [--json]
  run-batch <workflow> Submit a manifest of independent workflow runs to a running serve.
                      --manifest <file> [--concurrency K] [--detach] [--url <url>]
  batch               Batch store.  status <id> | list | cancel <id>
  models              List each agent's advertised models/effort/modes (probed live).  [--config <f>] [--agent <id>] [--match <text>]... [--json]
  compatibility       Validate recipes/manifests, resolve floating candidates, run exact canaries,
                      compare evidence, or inspect schedule status.
                      validate | resolve | run | compare | schedule status [--json]
  smoke               Run one explicitly acknowledged, bounded, fixed PONG probe.
                      --agent <id> --config <f> --acknowledge-billable [--out <f>]
  fallback-plan       Validate a local failed artifact and emit a host fallback recommendation.
                      --from <artifact> --host-agent <id> --config <f> --trusted-session-cwd <repo>
                      [--confirm-trusted-own-repo-read-only]
  provider-refresh    Compile exact provider-refresh plans or check captured provider-free evidence.
                      plan | check  (promotion, restart, resolution, and billable turns are separate)
  implement --input <file|-> Clone a repo, implement the task on a warm containerized agent, verify+review, hand off.
                      --repo <path> [--config <f>] [--base-ref <ref>] [--workflow <id>] [--strict-brief] [--merge [--onto <branch>]]
  merge <id>          Land an Approved run's commit into its source repo, re-authored to the operator.
                      [--config <f>] [--onto <branch>] [--integrate-current] [--force]
  init                Scaffold an a2a-bridge.toml + prompts.  --agents codex,claude [--dir <d>] [--force]
  validate            Validate config schema, registry, workflow DAGs, and prompt refs.
                      [--config <f>] [--examples-policy off|warn|deny] [--project-marker <text>]...
                      or --repo-hygiene [--artifact-allowlist <path>]
  serve               Run the A2A server.  [--config <path>]
  mcp                 Serve external-controller MCP over stdio; managed-agent loopback is refused.
                      [--config <path>] [--store <path>]
  task-spec           Inspect or validate typed task-spec inputs. schema | template | input
  provider-effect-key Provision the separately held V2 commitment key. create --out <absolute-new-path>
  prompt              Inspect the named prompt registry ([[prompts]]). list | show <id>  [--config <f>]
  containers          List / reap this config's managed containers (crash-orphan cleanup).  list | reap
  storage report      READ-ONLY audit of bridge-owned storage: payload class, bytes, live consumers,
                      git HEAD + source/origin containment, totals, free space.  [--config <f>] [--json]
  storage reap        DESTRUCTIVE. Delete idle runs' build targets / dependency caches, or the
                      quarantine clones whose content is verifiably on the source repo's main (D-1)
                      or whose run the owner dispositioned as abandoned, after boundary gates (held
                      operation lock, pinned root, live-consumer probe, git state + containment).
                      --build-targets | --clones [--dry-run] [--disposition-list <f>]
                      [--config <f>] [--json]
  submit              Send a unary message.  [skill] --input <file> [--context <id>] [--fork-from <id> | --handoff-from <id>] [--agent <id>] [--model <m>] [--effort <e>] [--mode <m>] [--cwd <dir>]
  task                Durable task store.  get | list | cancel | watch
  session             Warm session control.  status | release | cancel | clear | compact <contextId>
  doctor              Read-only preflight: config, agent commands/runtimes, egress, verify/review, store, MCP.  [--config <f>] [--json]

Run `a2a-bridge <subcommand> --help` for details. Quickstart + cwd/creds/concurrency notes: AGENTS.md.";

const MCP_USAGE: &str = "\
usage: a2a-bridge mcp [--config <path>] [--store <path>]
                      [--examples-policy off|warn|deny] [--project-marker <text>]...

Serve the external-controller MCP protocol over stdio. Managed-agent loopback is refused.
STDOUT is reserved for NDJSON MCP replies; tracing is written to STDERR.

  --config <path>  registry config (default: ./a2a-bridge.toml)
  --store <path>   override the [store] path for this MCP process
  --examples-policy off|warn|deny
                   optional examples/ hygiene policy for project-specific workflow material
  --project-marker <text>
                   non-empty marker string to match when --examples-policy is warn|deny; repeatable.
                   Passing a marker without --examples-policy implies warn.";

/// `serve` has no dedicated `_cmd` function (its body is inlined in `main()`), so this usage
/// constant lives beside the other top-level infra constants rather than beside a `fn`.
const SERVE_USAGE: &str = "\
usage: a2a-bridge serve [--config <path>]
       a2a-bridge                    (bare invocation is equivalent to `serve` with no --config)

Run the A2A server. `--config <path>` is a promise and must already exist; omitted, this reads
./a2a-bridge.toml from the CWD, which must ALSO already exist — `a2a-bridge init` is the only
thing that scaffolds a config (neither form of `serve` writes one anymore).
  --config <path>  registry config defining the agent registry + [server]/[store]/[workflows]/etc.
                   (default: ./a2a-bridge.toml)";

/// `doctor` has no dedicated `_cmd` in main.rs (it lives in `doctor.rs`), but per the W3-A convention
/// (see `SERVE_USAGE`) its usage constant is defined here so `dispatcher_help` can hand it out uniformly.
const DOCTOR_USAGE: &str = "\
usage: a2a-bridge doctor [--config <path>] [--json]

Read-only, advisory preflight: parses + validates the config, then reports on the things that most
commonly break a first run — agent commands/runtimes, api_key_env, sandbox egress (network/image),
[verify] and [review] infrastructure, the [store] path, MCP servers, the lsp_env containerized-MCP
trap, and configured credential bind-mounts. Every external probe is bounded (a wedged runtime is
reported, never hung on) and NOTHING is written to disk — doctor never spawns an agent turn, creates a
container, or touches the network beyond a local `<runtime> network|image inspect`.

  --config <path>  registry config to check (default: ./a2a-bridge.toml)
  --json           emit a stable {check, status, detail, remedy} JSON array instead of the text table

Exit code is 0 unless at least one check is `fail` (warnings alone exit 0).";

const SMOKE_USAGE: &str = "\
usage: a2a-bridge smoke --agent <id> --config <path> --acknowledge-billable
                        [--model <raw-id>] [--effort <level>] [--mode <id>]
                        [--session-cwd <trusted-repo>] [--timeout-secs <1..900>]
                        [--include-redacted-stderr] [--include-redacted-output-preview]
                        [--out <path>]
                        [--expected-config-sha256 <hex>
                         --expected-executable-sha256 <hex>
                         --expected-session-cwd <canonical-repo>
                         --expected-session-cwd-device <u64>
                         --expected-session-cwd-inode <u64>
                         --expected-session-cwd-object-sha256 <hex>
                         --expected-source-mount <canonical-root>
                         --expected-source-mount-device <u64>
                         --expected-source-mount-inode <u64>
                         --expected-source-mount-object-sha256 <hex>
                         --fallback-source-agent <id>
                         --require-host-fallback-eligible]

Run exactly one billable agent turn with the fixed prompt `Reply exactly PONG. Do not use tools.`.
There is no retry, fallback, workflow, resume, or caller-supplied prompt. The default timeout is 120
seconds and the hard maximum is 900 seconds. Without --out, stdout contains only the versioned JSON
artifact. Opaque stderr text is excluded unless --include-redacted-stderr explicitly opts into bounded
best-effort redaction. An explicit --out path must not already exist.";

const TASK_SPEC_USAGE: &str = "\
usage: a2a-bridge task-spec schema [type]
       a2a-bridge task-spec template <type>
       a2a-bridge task-spec input <file|->

Inspect and validate typed task-spec inputs. Use `task-spec schema` to discover valid
task types and `task-spec template <type>` to scaffold one.";

const PROVIDER_EFFECT_KEY_USAGE: &str = "\
usage: a2a-bridge provider-effect-key create --out <absolute-new-path>

Create one new 32-byte provider-effect commitment key from the operating-system CSPRNG. The
destination parent must already be an owner-private canonical directory. Existing files and links
are never overwritten, and key bytes are never printed.";

#[derive(Debug, Clone, PartialEq, Eq)]
enum TopSubcommand {
    RunWorkflow,
    Usage,
    WorkflowStats,
    RunBatch,
    Batch,
    Models,
    Compatibility,
    Implement,
    Merge,
    Containers,
    Storage,
    Submit,
    Task,
    Session,
    Init,
    Validate,
    Mcp,
    TaskSpec,
    ProviderEffectKey,
    ProviderRefresh,
    Prompt,
    Doctor,
    Smoke,
    FallbackPlan,
    Help,
    Serve,
    Unknown(String),
}

fn parse_top_subcommand(raw_args: &[String]) -> TopSubcommand {
    match raw_args.get(1).map(|s| s.as_str()) {
        Some("run-workflow") => TopSubcommand::RunWorkflow,
        Some("usage") => TopSubcommand::Usage,
        Some("workflow-stats") => TopSubcommand::WorkflowStats,
        Some("run-batch") => TopSubcommand::RunBatch,
        Some("batch") => TopSubcommand::Batch,
        Some("models") => TopSubcommand::Models,
        Some("compatibility") => TopSubcommand::Compatibility,
        Some("implement") => TopSubcommand::Implement,
        Some("merge") => TopSubcommand::Merge,
        Some("containers") => TopSubcommand::Containers,
        Some("storage") => TopSubcommand::Storage,
        Some("submit") => TopSubcommand::Submit,
        Some("task") => TopSubcommand::Task,
        Some("session") => TopSubcommand::Session,
        Some("init") => TopSubcommand::Init,
        Some("validate") => TopSubcommand::Validate,
        Some("mcp") => TopSubcommand::Mcp,
        Some("task-spec") => TopSubcommand::TaskSpec,
        Some("provider-effect-key") => TopSubcommand::ProviderEffectKey,
        Some("provider-refresh") => TopSubcommand::ProviderRefresh,
        Some("prompt") => TopSubcommand::Prompt,
        Some("doctor") => TopSubcommand::Doctor,
        Some("smoke") => TopSubcommand::Smoke,
        Some("fallback-plan") => TopSubcommand::FallbackPlan,
        Some("help") | Some("--help") | Some("-h") => TopSubcommand::Help,
        Some("serve") | None => TopSubcommand::Serve,
        Some(other) => TopSubcommand::Unknown(other.to_string()),
    }
}

/// Dispatcher-level `--help`/`-h` interception (wave 3, W3-A): if the first arg AFTER the
/// subcommand is `--help`/`-h`, return that subcommand's usage text so `main()` can print it
/// and exit 0 BEFORE any per-command parsing runs. Only `submit`/`task`/`session`/`serve`/
/// `merge`/`init` need this — every other subcommand already checks `--help` inside its own
/// parser. `init` is the dangerous case: its permissive `flag()` helper ignores unknown flags,
/// so without this check `a2a-bridge init --help` would silently scaffold files instead of
/// printing help. Nested forms (e.g. `task get --help`) are OUT of scope this wave — only the
/// first post-subcommand arg is checked.
///
/// `doctor` (W3-B) is ALSO listed here even though `doctor_cmd`'s own parser checks `--help` too
/// (belt-and-suspenders, matching the uniform "help is intercepted before any per-command work"
/// contract this map exists for) — unlike `mcp`, which relies solely on its own internal check.
fn dispatcher_help(sub: &TopSubcommand, raw_args: &[String]) -> Option<&'static str> {
    match raw_args.get(2).map(|s| s.as_str()) {
        Some("--help") | Some("-h") => {}
        _ => return None,
    }
    match sub {
        TopSubcommand::Submit => Some(SUBMIT_USAGE),
        TopSubcommand::Task => Some(TASK_USAGE),
        TopSubcommand::Session => Some(SESSION_USAGE),
        TopSubcommand::Serve => Some(SERVE_USAGE),
        TopSubcommand::Merge => Some(MERGE_USAGE),
        TopSubcommand::Init => Some(INIT_USAGE),
        TopSubcommand::Doctor => Some(DOCTOR_USAGE),
        TopSubcommand::Compatibility => Some(compatibility::USAGE),
        TopSubcommand::Smoke => Some(SMOKE_USAGE),
        TopSubcommand::FallbackPlan => Some(fallback_plan::USAGE),
        TopSubcommand::ProviderEffectKey => Some(PROVIDER_EFFECT_KEY_USAGE),
        TopSubcommand::ProviderRefresh => Some(provider_refresh::USAGE),
        _ => None,
    }
}

/// Resolve the static (config-time) ACP session cwd for an agent entry.
/// Resolution chain: `session_cwd` → `cwd` → `"."`.
/// The host child has no cwd (Supervised gets None); AcpConfig.cwd IS the ACP session cwd.
fn resolve_static_session_cwd(session_cwd: Option<&str>, cwd: Option<&str>) -> String {
    session_cwd.or(cwd).unwrap_or(".").to_string()
}

// ---------------------------------------------------------------------------
// `run-workflow` subcommand
// ---------------------------------------------------------------------------

const CODEX_ACP_ATTESTED_INTERNAL_ARG: &str = "__a2a-codex-acp-attested";
const CODEX_ACP_CHILD_ENV: &str = "A2A_BRIDGE_CODEX_ACP_PATH";

fn is_packaged_codex_wrapper_candidate(cmd: &str) -> bool {
    cmd == "codex-acp"
}

fn packaged_codex_attested_wrapper() -> Result<String, BridgeError> {
    std::env::current_exe()
        .map(|path| path.to_string_lossy().into_owned())
        .map_err(|error| BridgeError::ConfigInvalid {
            reason: format!("resolve a2a-bridge wrapper executable: {error}"),
        })
}

fn resolve_codex_acp_child() -> Result<String, BridgeError> {
    if let Some(raw) = std::env::var_os(CODEX_ACP_CHILD_ENV) {
        return canonical_codex_acp_child(PathBuf::from(raw));
    }
    let expected = format!("codex-acp{}", std::env::consts::EXE_SUFFIX);
    let path = std::env::var_os("PATH").ok_or_else(|| BridgeError::ConfigInvalid {
        reason: "codex-acp wrapper requires PATH or A2A_BRIDGE_CODEX_ACP_PATH".into(),
    })?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(&expected);
        if candidate.is_absolute() && candidate.is_file() {
            return canonical_codex_acp_child(candidate);
        }
    }
    Err(BridgeError::ConfigInvalid {
        reason: format!("codex-acp wrapper could not resolve {expected:?} on PATH"),
    })
}

fn canonical_codex_acp_child(path: PathBuf) -> Result<String, BridgeError> {
    let expected = format!("codex-acp{}", std::env::consts::EXE_SUFFIX);
    if !path.is_absolute() {
        return Err(BridgeError::ConfigInvalid {
            reason: format!("codex-acp child path must be absolute and name {expected}"),
        });
    }
    if path.file_name().and_then(|name| name.to_str()) != Some(expected.as_str()) {
        return Err(BridgeError::ConfigInvalid {
            reason: format!(
                "codex-acp child must name {expected}, got {}",
                path.display()
            ),
        });
    }
    let canonical = std::fs::canonicalize(&path).map_err(|error| BridgeError::ConfigInvalid {
        reason: format!("resolve codex-acp child {}: {error}", path.display()),
    })?;
    let metadata = std::fs::metadata(&canonical).map_err(|error| BridgeError::ConfigInvalid {
        reason: format!("stat codex-acp child {}: {error}", canonical.display()),
    })?;
    if !metadata.is_file() {
        return Err(BridgeError::ConfigInvalid {
            reason: format!("codex-acp child {} is not a file", canonical.display()),
        });
    }
    Ok(canonical.to_string_lossy().into_owned())
}

fn acp_prefix_attestation_transport(
    entry: &AgentEntry,
) -> bridge_acp::acp_backend::PrefixAttestationTransport {
    if entry.sandbox.is_none()
        && entry
            .cmd
            .as_deref()
            .is_some_and(is_packaged_codex_wrapper_candidate)
    {
        bridge_acp::acp_backend::PrefixAttestationTransport::PackagedCodexAcpAttested
    } else {
        bridge_acp::acp_backend::PrefixAttestationTransport::Unsupported
    }
}

/// Compose-or-raw: the `(runtime program, argv)` for spawning a `kind="acp"` agent. A `[sandbox]`
/// agent runs the runtime (docker) wrapping the agent cli; a raw agent runs `cmd`+`args` directly
/// (Slice A compat). BOTH `SpawnFn` closures (run-workflow + serve) call this, so the two paths can't
/// diverge. Unit-tested below; the Docker acceptance gate then proves it end-to-end.
#[cfg(test)]
fn acp_program_argv(
    entry: &AgentEntry,
    container_name: Option<&str>,
    labels: &[(String, String)],
    mcp_cwd: &str,
) -> Result<(String, Vec<String>), BridgeError> {
    acp_program_argv_bound(entry, container_name, labels, mcp_cwd, None)
}

fn acp_program_argv_bound(
    entry: &AgentEntry,
    container_name: Option<&str>,
    labels: &[(String, String)],
    mcp_cwd: &str,
    delivery: Option<&bridge_core::execution_policy::BoundMcpDeliveryV1>,
) -> Result<(String, Vec<String>), BridgeError> {
    let cmd = entry.cmd.as_deref().ok_or(BridgeError::ConfigInvalid {
        reason: format!("acp agent {} missing cmd", entry.id.as_str()),
    })?;
    // Native MCP delivery to the argv (ADR-0028): codex gets `-c mcp_servers.*` overrides; kiro gets
    // `--agent <name>` pointing at the agent-config the bridge writes in `acp_spawn_inputs`. claude
    // (Acp) gets MCP via the session/new param, not here. Empty `mcp` → unchanged args.
    use bridge_core::mcp::McpDelivery;
    let args = if let Some(delivery) = delivery {
        use bridge_core::execution_policy::BoundMcpDeliveryPayloadV1 as Payload;
        match (entry.mcp_delivery, delivery.payload()) {
            (McpDelivery::Acp, Payload::Acp(_)) => entry.args.clone(),
            (McpDelivery::CodexNative, Payload::CodexNative(suffix)) => {
                let mut args = entry.args.clone();
                args.extend(suffix.iter().cloned());
                args
            }
            (McpDelivery::KiroNative, Payload::KiroNative { agent_name, .. }) => {
                let mut args = entry.args.clone();
                args.push("--agent".to_string());
                args.push(agent_name.clone());
                args
            }
            _ => {
                return Err(BridgeError::ConfigMismatch {
                    field: "bound_mcp_delivery",
                });
            }
        }
    } else if entry.mcp.is_empty() {
        entry.args.clone()
    } else {
        match entry.mcp_delivery {
            McpDelivery::CodexNative => {
                let mut a = entry.args.clone();
                a.extend(bridge_core::mcp::render_codex_mcp_args(&entry.mcp, mcp_cwd));
                a
            }
            McpDelivery::KiroNative => {
                // `--agent` follows the `acp` subcommand already in `entry.args`; the named config
                // (with prism) is written host-side at spawn. kiro MCP is host-only (config guard).
                let mut a = entry.args.clone();
                a.push("--agent".to_string());
                a.push(bridge_core::mcp::kiro_agent_name(entry.id.as_str()));
                a
            }
            McpDelivery::Acp => entry.args.clone(),
        }
    };
    Ok(match (&entry.sandbox, container_name) {
        // Named (`:ro` reaper) container when the caller supplied a name.
        (Some(sb), Some(name)) => {
            bridge_core::sandbox::compose_sandbox_named(sb, name, cmd, &args, labels)
        }
        (Some(sb), None) => bridge_core::sandbox::compose_sandbox(sb, cmd, &args, labels),
        (None, _) if is_packaged_codex_wrapper_candidate(cmd) => {
            let child = resolve_codex_acp_child()?;
            let mut wrapper_args = vec![
                CODEX_ACP_ATTESTED_INTERNAL_ARG.to_string(),
                "--codex-acp".to_string(),
                child,
                "--".to_string(),
            ];
            wrapper_args.extend(args);
            (packaged_codex_attested_wrapper()?, wrapper_args)
        }
        (None, _) => (cmd.to_string(), args),
    })
}

/// Write the bridge-managed kiro agent-config to `~/.kiro/agents/<name>.json` for `KiroNative` delivery
/// (ADR-0028). Overwrites a stable per-agent name each spawn (no cleanup — a benign managed config).
/// `{cwd}` is the spawn cwd; kiro is host-only for MCP (the config guard rejects `KiroNative` + sandbox).
fn write_kiro_agent_config(entry: &AgentEntry, cwd: &str) -> Result<(), BridgeError> {
    let name = bridge_core::mcp::kiro_agent_name(entry.id.as_str());
    let home = std::env::var("HOME").map_err(|_| BridgeError::ConfigInvalid {
        reason: "kiro MCP delivery needs $HOME to locate ~/.kiro/agents".into(),
    })?;
    let dir = std::path::Path::new(&home).join(".kiro").join("agents");
    std::fs::create_dir_all(&dir).map_err(|e| BridgeError::ConfigInvalid {
        reason: format!("kiro agents dir {dir:?}: {e}"),
    })?;
    let path = dir.join(format!("{name}.json"));
    let cfg = bridge_core::mcp::render_kiro_agent_config(&entry.mcp, cwd, &name);
    std::fs::write(&path, cfg).map_err(|e| BridgeError::ConfigInvalid {
        reason: format!("write kiro agent config {path:?}: {e}"),
    })?;
    Ok(())
}

fn write_bound_kiro_agent_config(agent_name: &str, json: &str) -> Result<(), BridgeError> {
    let digest = agent_name
        .strip_prefix("a2a-mcp-v2-")
        .filter(|digest| {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
        .ok_or(BridgeError::ConfigMismatch {
            field: "bound_kiro_agent_name",
        })?;
    let _ = digest;
    let home = std::env::var("HOME").map_err(|_| BridgeError::ConfigInvalid {
        reason: "kiro MCP delivery needs $HOME to locate ~/.kiro/agents".into(),
    })?;
    let dir = std::path::Path::new(&home).join(".kiro").join("agents");
    std::fs::create_dir_all(&dir).map_err(|error| BridgeError::ConfigInvalid {
        reason: format!("kiro agents dir {dir:?}: {error}"),
    })?;
    let path = dir.join(format!("{agent_name}.json"));

    let verify_existing = || -> Result<(), BridgeError> {
        let metadata =
            std::fs::symlink_metadata(&path).map_err(|error| BridgeError::ConfigInvalid {
                reason: format!("inspect bound kiro agent config {path:?}: {error}"),
            })?;
        if !metadata.file_type().is_file() {
            return Err(BridgeError::ConfigInvalid {
                reason: format!("bound kiro agent config {path:?} is not a regular file"),
            });
        }
        let existing = std::fs::read(&path).map_err(|error| BridgeError::ConfigInvalid {
            reason: format!("read bound kiro agent config {path:?}: {error}"),
        })?;
        if existing != json.as_bytes() {
            return Err(BridgeError::ConfigMismatch {
                field: "bound_kiro_agent_config",
            });
        }
        Ok(())
    };
    if path.exists() {
        return verify_existing();
    }

    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    match options.open(&path) {
        Ok(mut file) => {
            file.write_all(json.as_bytes())
                .and_then(|()| file.sync_all())
                .map_err(|error| BridgeError::ConfigInvalid {
                    reason: format!("write bound kiro config {path:?}: {error}"),
                })?;
            file.set_permissions(std::fs::Permissions::from_mode(0o400))
                .map_err(|error| BridgeError::ConfigInvalid {
                    reason: format!("make bound kiro config owner-read-only: {error}"),
                })?;
            file.sync_all()
                .map_err(|error| BridgeError::ConfigInvalid {
                    reason: format!("sync bound kiro config {path:?}: {error}"),
                })?;
            std::fs::File::open(&dir)
                .and_then(|directory| directory.sync_all())
                .map_err(|error| BridgeError::ConfigInvalid {
                    reason: format!("sync kiro agents dir {dir:?}: {error}"),
                })?;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => verify_existing(),
        Err(error) => Err(BridgeError::ConfigInvalid {
            reason: format!("publish bound kiro config {path:?}: {error}"),
        }),
    }
}

/// Build `(program, argv, AcpConfig)` for a `kind=acp` agent, attaching the `:ro` container reaper when the
/// sandbox is `access=ro` (owner-scoped name `a2a-ro-<owner>-<nonce>` + a `docker rm -f` reap_fn). Shared by
/// BOTH spawn factories (`make_spawn_fn` + `serve`) so the `:ro` naming/reaping can't diverge.
fn acp_spawn_inputs(
    entry: &AgentEntry,
    cwd: PathBuf,
    owner_config_path: &std::path::Path,
    run: &bridge_core::run_identity::RunHandle,
) -> Result<(String, Vec<String>, bridge_acp::acp_backend::AcpConfig), BridgeError> {
    acp_spawn_inputs_with_cwd_binding(entry, cwd, owner_config_path, run, false, None)
}

fn acp_spawn_inputs_bound(
    entry: &AgentEntry,
    cwd: PathBuf,
    owner_config_path: &std::path::Path,
    run: &bridge_core::run_identity::RunHandle,
    effect: &bridge_core::execution_policy::BoundProviderEffectV1,
) -> Result<(String, Vec<String>, bridge_acp::acp_backend::AcpConfig), BridgeError> {
    acp_spawn_inputs_with_cwd_binding(entry, cwd, owner_config_path, run, false, Some(effect))
}

fn acp_spawn_inputs_with_cwd_binding(
    entry: &AgentEntry,
    cwd: PathBuf,
    owner_config_path: &std::path::Path,
    run: &bridge_core::run_identity::RunHandle,
    preserve_object_cwd: bool,
    bound_effect: Option<&bridge_core::execution_policy::BoundProviderEffectV1>,
) -> Result<(String, Vec<String>, bridge_acp::acp_backend::AcpConfig), BridgeError> {
    use bridge_core::domain::MountAccess;
    // Increment A: a `:ro` reader carries the run-id in its name (no same-owner concurrent clash) + the
    // full managed label set (so `recover_orphans`/`containers` classify it). `repo`/`cwd` are display-only.
    let cwd_str = cwd.to_string_lossy().to_string();
    // prism's CPG cache is keyed by the --repo PATH: a NON-canonical path hashes to a different (cold,
    // possibly stale) entry. Canonicalize the cwd used for MCP `{cwd}` so the agent deterministically
    // hits the warmed entry (warm the SAME canonical path). The `:rw` implementor already does this via
    // `rw_canon`. Falls back to the raw cwd if canonicalize fails (e.g. unit tests, missing dir).
    let mcp_cwd = if let Some(effect) = bound_effect {
        let frozen = effect.frozen();
        if cwd.as_os_str() != std::ffi::OsStr::new(frozen.effect.effective_session_cwd.as_str())
            || frozen.effect.mcp_delivery_digest != *effect.delivery().digest()
        {
            return Err(BridgeError::ConfigMismatch {
                field: "bound_provider_effect",
            });
        }
        frozen.effect.effective_session_cwd.as_str().to_owned()
    } else if preserve_object_cwd {
        if !cwd.is_absolute() {
            return Err(BridgeError::ConfigInvalid {
                reason: "pinned host composition cwd must be absolute".into(),
            });
        }
        cwd_str.clone()
    } else {
        std::fs::canonicalize(&cwd)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| cwd_str.clone())
    };
    if let Some(sandbox) = &entry.sandbox {
        bridge_core::sandbox::validate_container_infrastructure(sandbox)?;
    }
    // kiro MCP delivery (ADR-0028): write the named agent-config (prism, {cwd}-substituted) to
    // ~/.kiro/agents/<name>.json BEFORE spawn; `acp_program_argv` points kiro at it via `--agent`.
    if matches!(
        entry.mcp_delivery,
        bridge_core::mcp::McpDelivery::KiroNative
    ) {
        if let Some(effect) = bound_effect {
            let bridge_core::execution_policy::BoundMcpDeliveryPayloadV1::KiroNative {
                agent_name,
                json,
            } = effect.delivery().payload()
            else {
                return Err(BridgeError::ConfigMismatch {
                    field: "bound_mcp_delivery",
                });
            };
            write_bound_kiro_agent_config(agent_name, json)?;
        } else if !entry.mcp.is_empty() {
            write_kiro_agent_config(entry, &mcp_cwd)?;
        }
    }
    let (ro_name, labels) = match entry
        .sandbox
        .as_ref()
        .filter(|sb| matches!(sb.access, MountAccess::Ro))
    {
        Some(sb) => {
            let owner = container_owner(owner_config_path, &sb.mount, entry.id.as_str());
            let name = bridge_core::sandbox::a2a_name(
                "ro",
                &owner,
                &run.instance_id,
                &implement::nonce(8),
            );
            let labels = run
                .labels(
                    "ro",
                    "oneshot",
                    entry.id.as_str(),
                    &owner,
                    Some(cwd_str.as_str()),
                    Some(cwd_str.as_str()),
                )
                .to_arg_pairs();
            (Some(name), labels)
        }
        None => (None, Vec::new()),
    };
    let (program, argv) = acp_program_argv_bound(
        entry,
        ro_name.as_deref(),
        &labels,
        &mcp_cwd,
        bound_effect.map(bridge_core::execution_policy::BoundProviderEffectV1::delivery),
    )?;
    let container = ro_name.map(|name| {
        bridge_acp::acp_backend::ContainerReap::production(
            entry
                .sandbox
                .as_ref()
                .map(|sb| sb.runtime().to_string())
                .unwrap_or_else(|| "docker".to_string()),
            name,
        )
    });
    // MCP environment values are already held by the bridge and can be echoed
    // by an adapter error. Treat them as credential-shaped diagnostic inputs;
    // mounted auth files remain out of scope and are deliberately not read just
    // to expand the redaction set.
    let mut mcp_redaction_values = bridge_core::mcp::env_redaction_values(&entry.mcp, &cwd_str);
    mcp_redaction_values.extend(bridge_core::mcp::env_redaction_values(&entry.mcp, &mcp_cwd));
    let diagnostic_redactor =
        bridge_core::diagnostics::DiagnosticRedactor::new(mcp_redaction_values);
    let mut child_env_remove: Vec<String> = entry
        .mcp
        .iter()
        .flat_map(|server| server.env.iter())
        .filter_map(|(_, source)| source.source_name().map(str::to_owned))
        .collect();
    child_env_remove.sort();
    child_env_remove.dedup();
    let acp = bridge_acp::acp_backend::AcpConfig {
        agent_id: entry.id.as_str().to_string(),
        adapter_command: entry.cmd.clone(),
        cwd,
        model: entry.model.clone(),
        mode: entry.mode.clone(),
        auth_method: entry.auth_method.clone(),
        pre_authenticated: entry.pre_authenticated,
        rename_new_sessions: entry.rename_new_sessions,
        container,
        watchdog: entry.watchdog.clone(),
        liveness: entry.liveness,
        diagnostic_redactor,
        child_env_remove,
        prefix_attestation_transport: acp_prefix_attestation_transport(entry),
        // ACP-param MCP delivery (claude): the entry's MCP servers ride `session/new`. Codex/kiro
        // native delivery leaves this empty (they get MCP via their native channel, not the param).
        mcp: if matches!(entry.mcp_delivery, bridge_core::mcp::McpDelivery::Acp) {
            entry.mcp.clone()
        } else {
            Vec::new()
        },
        ..bridge_acp::acp_backend::AcpConfig::default()
    };
    Ok((program, argv, acp))
}

/// Production [`bridge_container::ContainerSpawn`]: spawn a real `AcpBackend` inside the composed
/// container and apply the system policy (mirrors the `Acp` arm's `.with_policy`). The policy lives
/// HERE, not on `ContainerRwBackend` (which only forwards to the inner).
struct AcpContainerSpawn {
    policy: Arc<dyn bridge_core::ports::PolicyEngine>,
    permission_registry: Option<Arc<PermissionRegistry>>,
    perm_timeout_ms: u64,
}
#[async_trait::async_trait]
impl bridge_container::ContainerSpawn for AcpContainerSpawn {
    async fn set_host_custody(
        &self,
        runtime: &str,
        id: &str,
        held: bool,
    ) -> Result<(), BridgeError> {
        bridge_container::set_container_host_custody(runtime, id, held).await
    }

    fn validate_infrastructure(
        &self,
        sandbox: &bridge_core::domain::SandboxConfig,
    ) -> Result<(), BridgeError> {
        bridge_core::sandbox::validate_container_infrastructure(sandbox)
    }

    async fn spawn(
        &self,
        program: &str,
        argv: &[String],
        cfg: bridge_acp::acp_backend::AcpConfig,
        request: &bridge_container::ContainerSpawnRequestV1,
    ) -> Result<bridge_container::ContainerSpawnResultV1, BridgeError> {
        let argv_ref: Vec<&str> = argv.iter().map(String::as_str).collect();
        let controller = cfg
            .container
            .as_ref()
            .map(bridge_acp::acp_backend::ContainerReap::production_controller);
        let mut be = bridge_acp::acp_backend::AcpBackend::spawn_observed_with_container_controller(
            program,
            &argv_ref,
            cfg,
            Arc::new(bridge_core::diagnostics::NoopDiagnosticObserver::default()),
            controller,
        )
        .await?
        .with_policy(Arc::clone(&self.policy));
        if let Some(reg) = &self.permission_registry {
            be = be
                .with_permission_registry(Arc::clone(reg))
                .with_permission_timeout_ms(self.perm_timeout_ms);
        }
        let evidence =
            bridge_core::reaper::production_container_identity(&request.runtime, &request.name)
                .await
                .map_err(|_| BridgeError::IdentityUnavailable)?;
        Ok(bridge_container::ContainerSpawnResultV1 {
            backend: Arc::new(be) as Arc<dyn bridge_core::ports::AgentBackend>,
            immutable_container_id: evidence.immutable_container_id,
            ownership_labels: evidence.ownership_labels,
        })
    }

    async fn spawn_observed(
        &self,
        program: &str,
        argv: &[String],
        cfg: bridge_acp::acp_backend::AcpConfig,
        request: &bridge_container::ContainerSpawnRequestV1,
        observer: Arc<dyn bridge_core::ports::DiagnosticObserver>,
    ) -> Result<bridge_container::ContainerSpawnResultV1, BridgeError> {
        let argv_ref: Vec<&str> = argv.iter().map(String::as_str).collect();
        let controller = cfg
            .container
            .as_ref()
            .map(bridge_acp::acp_backend::ContainerReap::production_controller);
        let mut be = bridge_acp::acp_backend::AcpBackend::spawn_observed_with_container_controller(
            program, &argv_ref, cfg, observer, controller,
        )
        .await?
        .with_policy(Arc::clone(&self.policy));
        if let Some(reg) = &self.permission_registry {
            be = be
                .with_permission_registry(Arc::clone(reg))
                .with_permission_timeout_ms(self.perm_timeout_ms);
        }
        let evidence =
            bridge_core::reaper::production_container_identity(&request.runtime, &request.name)
                .await
                .map_err(|_| BridgeError::IdentityUnavailable)?;
        Ok(bridge_container::ContainerSpawnResultV1 {
            backend: Arc::new(be) as Arc<dyn bridge_core::ports::AgentBackend>,
            immutable_container_id: evidence.immutable_container_id,
            ownership_labels: evidence.ownership_labels,
        })
    }
}

/// Stable per-instance owner token for `ContainerRw` container names: hash of the canonical config
/// path + the mount anchor + the agent id. STABLE across restarts (a restarted process reaps its OWN
/// crash orphans) and UNIQUE per agent (two `container_rw` agents can't collide / cross-reap).
fn container_owner(config_path: &std::path::Path, mount: &str, agent_id: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    config_path.hash(&mut h);
    mount.hash(&mut h);
    agent_id.hash(&mut h);
    format!("{:016x}", h.finish())
}

fn worktree_owner(config_path: &std::path::Path, agent_id: &str) -> String {
    bridge_worktree::workflow_planner::stable_worktree_owner(config_path, agent_id)
}

/// Epoch-seconds string for the display-only `a2a.start` label (no RFC3339 dep; `containers list` shows
/// `age = now - start`).
fn epoch_secs() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_default()
}

/// The `(runtime, owner)` sweep targets for THIS bridge instance's `:ro` agents. Reads the SNAPSHOT
/// (normalized mount + typed kind/access) so the owner matches the spawn-time owner; `config_path` must be
/// the SAME (canonical) value `make_spawn_fn` is given. Scoped per (config, mount, agent) owner so a
/// CONCURRENT bridge's containers are untouched.
fn ro_sweep_targets(
    snapshot: &bridge_core::domain::RegistrySnapshot,
    config_path: &std::path::Path,
) -> Vec<(String, String)> {
    use bridge_core::domain::{AgentKind, MountAccess};
    let mut targets = Vec::new();
    for entry in &snapshot.entries {
        let Some(sb) = entry.sandbox.as_ref() else {
            continue;
        };
        if entry.kind != AgentKind::Acp || !matches!(sb.access, MountAccess::Ro) {
            continue;
        }
        let owner = container_owner(config_path, &sb.mount, entry.id.as_str());
        targets.push((sb.runtime().to_string(), owner));
    }
    targets
}

/// `(runtime, owner)` sweep targets for THIS instance's `:rw` (ContainerRw) agents — mirrors
/// [`ro_sweep_targets`]. The owner is computed from the SAME `(config_path, mount, agent_id)` triple as
/// the warm backend's spawn-time owner (via [`container_owner`]), so the guard sweeps the right containers
/// (spec §5 silent-leak guard).
fn rw_sweep_targets(
    snapshot: &bridge_core::domain::RegistrySnapshot,
    config_path: &std::path::Path,
) -> Vec<(String, String)> {
    use bridge_core::domain::AgentKind;
    let mut targets = Vec::new();
    for entry in &snapshot.entries {
        let Some(sb) = entry.sandbox.as_ref() else {
            continue;
        };
        if entry.kind != AgentKind::ContainerRw {
            continue;
        }
        let owner = container_owner(config_path, &sb.mount, entry.id.as_str());
        targets.push((sb.runtime().to_string(), owner));
    }
    targets
}

/// The STABLE owner token for THIS config's verify containers: `container_owner(config_path, repo_canon,
/// "verify")`, keyed on the CANONICALIZED SOURCE repo path — the SAME key [`verify::cache_volume_name`]
/// hashes over — never the per-run quarantine clone. Mirrors [`rw_sweep_targets`]/[`ro_sweep_targets`]'s
/// `container_owner(config_path, mount, agent_id)` derivation (`agent_id = "verify"`, since verify
/// containers aren't a registry entry).
///
/// This is corrective, not cosmetic: `recover_orphans` is the crash-path sweep — it runs at the START of
/// the NEXT process and must RECOMPUTE an owner from data that outlives the dead process. `RunEndGuard`
/// (this process's own `Drop` guard) never runs under SIGKILL, so `recover_orphans` is the only mechanism
/// that reaps a SIGKILLed bridge's verify orphan. Keying the owner on the per-run clone (as an earlier
/// revision did) would make it different every run — unrecoverable, since the next process can never
/// reproduce a dead process's nonce'd clone path. Keying on `repo` (stable across runs, exactly like the
/// `:rw` impl agent's owner is stable because it's keyed on the STATIC config-declared `sb.mount`, not a
/// per-turn path) makes the owner reconstructible by any later process that reads the same config. ALWAYS
/// computable (even when `[verify]` itself is absent/invalid) so a caller that unconditionally threads an
/// owner string through never needs a placeholder — naming is simply inert when verify never runs.
fn verify_owner_token(config_path: &std::path::Path, repo: &std::path::Path) -> String {
    let repo_canon = std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    container_owner(config_path, &repo_canon.to_string_lossy(), "verify")
}

/// The `(runtime, owner)` sweep target for THIS run's verify containers, when `[verify]` is configured and
/// valid — `None` otherwise (nothing to sweep: no `[verify]` block declares no runtime at all, matching
/// how `rw_sweep_targets`/`ro_sweep_targets` only emit a target for an entry that actually has a
/// sandbox). `owner` is [`verify_owner_token`]; see its doc for why it must be repo-keyed, not clone-keyed.
fn verify_sweep_target(
    verify_cfg: &Option<Result<verify::VerifyConfig, config::ConfigError>>,
    config_path: &std::path::Path,
    repo: &std::path::Path,
) -> Option<(String, String)> {
    let vcfg = verify_cfg.as_ref()?.as_ref().ok()?;
    let owner = verify_owner_token(config_path, repo);
    let runtime = vcfg
        .runtime
        .as_deref()
        .unwrap_or(bridge_core::domain::DEFAULT_RUNTIME)
        .to_string();
    Some((runtime, owner))
}

/// B2: run a blocking closure on tokio's blocking pool so it can't park a runtime worker. Used at the
/// few call sites where genuinely-blocking work (a container-runtime CLI shell-out) runs on a LIVE
/// async runtime — NOT for one-shot CLI commands or pre-bind boot sweeps, where a parked worker has no
/// victim. The `.expect` restores normal panic-propagation (spawn_blocking turns a panic into a JoinError).
async fn run_blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f)
        .await
        .expect("blocking task panicked")
}

/// PURE. The deduped `(runtime, owner)` set [`recover_orphans`] sweeps: this instance's `:rw` ∪ `:ro`
/// owners, plus the verify sweep target when the caller passes one (see [`verify_sweep_target`]).
/// Extracted so the "a verify owner is in the recovery set" claim is a direct, fast unit-testable
/// assertion rather than something only observable through `recover_orphans`'s real Docker I/O.
fn recovery_owners(
    snapshot: &bridge_core::domain::RegistrySnapshot,
    config_path: &std::path::Path,
    verify_owner: Option<(&str, &str)>,
) -> Vec<(String, String)> {
    let mut owners: Vec<(String, String)> = Vec::new();
    owners.extend(rw_sweep_targets(snapshot, config_path));
    owners.extend(ro_sweep_targets(snapshot, config_path));
    if let Some((runtime, owner)) = verify_owner {
        owners.push((runtime.to_string(), owner.to_string()));
    }
    owners.sort();
    owners.dedup();
    owners
}

/// Increment A before-first-use crash-orphan recovery (replaces the owner-name boot sweeps). For every
/// owner THIS process can spawn (`:rw` ContainerRw ∪ `:ro` sandboxed Acp ∪ the verify owner when
/// `verify_owner` is `Some` — F-1 item 1's review fix), [`classify_sweep`] inspects the owner's MANAGED
/// containers and reaps ONLY the DEAD ones (same host + a FREE flock lease). A live concurrent run holds
/// its lease → its containers classify Alive → spared. Idempotent + best-effort, so it's safe to call at
/// every entry point (one-shots once; serve at startup AND on each hot-reload). This is the SIGKILL-
/// covering crash path: it runs at the START of the NEXT process, unlike `RunEndGuard` (a same-process
/// `Drop` guard that never runs under SIGKILL).
fn recover_orphans(
    snapshot: &bridge_core::domain::RegistrySnapshot,
    config_path: &std::path::Path,
    host: &str,
    verify_owner: Option<(&str, &str)>,
) {
    use bridge_core::liveness::FsLeaseProbe;
    let owners = recovery_owners(snapshot, config_path, verify_owner);
    // Reap every owner's DEAD orphans FIRST, collecting their (shared) lease files; delete the leases ONCE
    // at the end. A crashed run's containers span multiple owners but share one lease — deleting it per-owner
    // would blind the later owners' sweeps (absent lease → Unknown → spared → leak; live-gate finding).
    let mut dead_leases: Vec<String> = Vec::new();
    let mut failed = false;
    for (runtime, owner) in owners {
        match bridge_core::reaper::classify_sweep(&runtime, &owner, host, &FsLeaseProbe) {
            Ok(leases) => dead_leases.extend(leases),
            Err(error) => {
                eprintln!(
                    "orphan recovery failed for owner {owner}: {error}; retaining recovery leases"
                );
                failed = true;
            }
        }
    }
    // A failed owner may still have containers referencing any successful owner's leases.
    if failed {
        return;
    }
    dead_leases.sort();
    dead_leases.dedup();
    for lease in dead_leases {
        let _ = std::fs::remove_file(&lease);
    }
}

/// The DISTINCT container runtimes this process uses (across its `:rw` + `:ro` owners, plus `[verify]`'s
/// runtime when the caller runs verify) — the set the [`RunEndGuard`] must sweep this run's `a2a.run`
/// label over. `verify_runtime` (F-1 item 1) closes the gap where `[verify].runtime` differs from every
/// agent sandbox's runtime: without it a verify container's runtime would never be swept, so the
/// END-sweep backstop couldn't reach it even though it now carries the `a2a.run` label.
fn run_guard_runtimes(
    snapshot: &bridge_core::domain::RegistrySnapshot,
    config_path: &std::path::Path,
    verify_runtime: Option<&str>,
) -> Vec<String> {
    let mut rts: Vec<String> = rw_sweep_targets(snapshot, config_path)
        .into_iter()
        .chain(ro_sweep_targets(snapshot, config_path))
        .map(|(runtime, _owner)| runtime)
        .chain(verify_runtime.map(str::to_string))
        .collect();
    rts.sort();
    rts.dedup();
    rts
}

/// A clone's `a2a.cwd` label selects all process-run IDs that have written it, including
/// pre-checkpoint implementations and earlier resume generations. Requiring complete absence
/// (even of stopped/paused containers) avoids trusting a stale state observation at entry.
async fn confirm_clone_containers_absent(
    runtimes: &[String],
    clone: &Path,
) -> Result<(), BoxError> {
    if !bridge_controller::clone_config::policy_for(clone).enabled {
        return Ok(());
    }
    if runtimes.is_empty() {
        return Err("implement: cannot query container runtime: no runtime configured; stopping before host git (clone kept)".into());
    }
    let canonical_clone = std::fs::canonicalize(clone).map_err(|e| {
        format!(
            "implement: cannot canonicalize clone path: {e}; stopping before host git (clone kept)"
        )
    })?;
    let cwd_filter = format!("label=a2a.cwd={}", canonical_clone.display());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    // First exclude writers using runtime-owned labels, before reading any agent-writable
    // run record. A surviving agent must not race reads of that record.
    for runtime in runtimes {
        confirm_container_filter_absent(runtime, &cwd_filter, deadline).await?;
    }
    let run_ids = implement_resume::container_run_ids(clone)?;
    for runtime in runtimes {
        for id in &run_ids {
            confirm_container_filter_absent(runtime, &format!("label=a2a.run={id}"), deadline)
                .await?;
        }
    }
    Ok(())
}

async fn confirm_container_filter_absent(
    runtime: &str,
    filter: &str,
    deadline: tokio::time::Instant,
) -> Result<(), BoxError> {
    let mut command = std::process::Command::new(runtime);
    command.args([
        "ps",
        "-aq",
        "--filter",
        "label=a2a.managed=1",
        "--filter",
        filter,
    ]);
    let output = bridge_core::control_command::output_async(
        command,
        deadline.into_std(),
        Default::default(),
    )
    .await;
    match output {
        Ok(out) if out.status.success() && out.stdout.iter().all(u8::is_ascii_whitespace) => Ok(()),
        Ok(out) if out.status.success() => Err(format!(
            "implement: container for this run still present or running in {runtime}; stopping before host git (clone kept)"
        ).into()),
        _ => Err(format!(
            "implement: cannot query container runtime {runtime}; stopping before host git (clone kept)"
        ).into()),
    }
}

async fn prepare_clone_entry(
    raw: &str,
    config_path: &Path,
    clone: &Path,
    source_repo: &Path,
    recover: bool,
) -> Result<Vec<String>, BoxError> {
    if !bridge_controller::clone_config::policy_for(clone).enabled {
        return Ok(Vec::new());
    }
    let cfg = config::RegistryConfig::parse(raw)?;
    let verify_cfg = cfg.verify.as_ref().map(|t| t.to_config());
    let snapshot = cfg.into_snapshot()?;
    let config_path = std::fs::canonicalize(config_path)?;
    let verify_target = verify_sweep_target(&verify_cfg, &config_path, source_repo);
    let runtimes = run_guard_runtimes(
        &snapshot,
        &config_path,
        verify_target.as_ref().map(|(runtime, _)| runtime.as_str()),
    );
    if recover {
        recover_orphans(
            &snapshot,
            &config_path,
            &bridge_core::liveness::host_id(),
            verify_target
                .as_ref()
                .map(|(runtime, owner)| (runtime.as_str(), owner.as_str())),
        );
    }
    confirm_clone_containers_absent(&runtimes, clone).await?;
    Ok(runtimes)
}

/// RAII END-sweep for one-shot commands (`implement`/`run-workflow`): on drop (any return path) it
/// synchronously reaps THIS run's containers — both `:rw` and `:ro` — by the `a2a.run` label, across every
/// runtime in use. Label-scoped (not owner-name), so a CONCURRENT run's containers (a different `a2a.run`)
/// are NEVER touched. Synchronous because the per-backend Drop reaper detaches its `docker rm -f`, which
/// races process exit on a one-shot (the runtime can die before the detached task runs — live-gate finding).
/// Declared BEFORE the warm backend so it drops AFTER it (warm `retire` reaps first; this is the backstop).
struct RunEndGuard {
    runtimes: Vec<String>,
    instance_id: String,
}
impl Drop for RunEndGuard {
    fn drop(&mut self) {
        for runtime in &self.runtimes {
            if let Err(error) = bridge_core::reaper::run_scoped_reap(runtime, &self.instance_id) {
                eprintln!("run-end container cleanup failed: {error}");
            }
        }
    }
}

/// Own the operation lock from pre-clone admission through return-path container settlement.
/// Fields drop in declaration order: even when merge admission returns an error, the container
/// backstop finishes before the liveness lease and persistent operation lock are released.
/// Landing alone takes the operation lock.
struct ImplementRunCustody {
    run_end: Option<RunEndGuard>,
    lease: Option<bridge_core::liveness::LeaseGuard>,
    operation: Option<bridge_core::liveness::PersistentLockGuard>,
}

impl ImplementRunCustody {
    fn acquire(clone: &Path) -> Result<Self, String> {
        Ok(Self {
            run_end: None,
            lease: None,
            operation: Some(implement_resume::acquire_operation_lock(clone)?),
        })
    }
}

/// Build a [`bridge_container::ContainerRwConfig`] from a ContainerRw agent entry — shared by
/// [`make_spawn_fn`] (per-turn) and the warm `implement` path so both compose the SAME container.
fn container_rw_cfg_from_entry(
    entry: &AgentEntry,
    run: &bridge_core::run_identity::RunHandle,
) -> Result<bridge_container::ContainerRwConfig, BridgeError> {
    let sb = entry.sandbox.clone().ok_or(BridgeError::ConfigInvalid {
        reason: format!("container_rw agent {} requires sandbox", entry.id.as_str()),
    })?;
    let cmd = entry.cmd.clone().ok_or(BridgeError::ConfigInvalid {
        reason: format!("container_rw agent {} requires cmd", entry.id.as_str()),
    })?;
    Ok(bridge_container::ContainerRwConfig {
        sandbox: sb,
        adapter_command: cmd.clone(),
        cmd,
        args: entry.args.clone(),
        mcp: entry.mcp.clone(),
        mcp_delivery: entry.mcp_delivery,
        model: entry.model.clone(),
        mode: entry.mode.clone(),
        auth_method: entry.auth_method.clone(),
        pre_authenticated: entry.pre_authenticated,
        rename_new_sessions: entry.rename_new_sessions,
        watchdog: entry.watchdog.clone(),
        liveness: entry.liveness,
        liveness_board: None,
        handshake_timeout: bridge_acp::acp_backend::AcpConfig::default().handshake_timeout,
        cancel_grace: bridge_acp::acp_backend::AcpConfig::default().cancel_grace,
        resource_flight_attempt_v3: None,
        run: run.clone(),
        agent: entry.id.as_str().to_string(),
    })
}

#[derive(Clone)]
struct WorktreeRuntimeCfg {
    enabled: bool,
    root: String,
    allowed_root: Option<bridge_core::SessionCwd>,
}

fn default_worktrees_root() -> String {
    let root = std::env::var("HOME")
        .map(|home| PathBuf::from(home).join(".a2a-bridge").join("worktrees"))
        .unwrap_or_else(|_| PathBuf::from("/tmp").join("a2a-bridge").join("worktrees"));
    root.to_string_lossy().into_owned()
}

fn worktree_runtime_parts(
    cfg: &RegistryConfig,
) -> Result<Option<(String, bridge_core::SessionCwd)>, String> {
    let Some(w) = cfg.worktrees.as_ref().filter(|w| w.enabled) else {
        return Ok(None);
    };
    let allowed = cfg
        .allowed_cwd_root
        .as_deref()
        .ok_or_else(|| "[worktrees] enabled requires allowed_cwd_root".to_string())?;
    let allowed_root = bridge_core::SessionCwd::parse(allowed)
        .map_err(|e| format!("[worktrees]: invalid allowed_cwd_root: {e:?}"))?;
    let root = w.root.clone().unwrap_or_else(default_worktrees_root);
    config::preflight_worktrees_root(std::path::Path::new(&root), Some(&allowed_root))
        .map_err(|e| e.to_string())?;
    Ok(Some((root, allowed_root)))
}

/// Resolve `[worktrees]` into a runtime cfg. Worktrees are opt-in, host-only, and require
/// `allowed_cwd_root` so the decorator can self-gate before any git operation. `[worktrees]`
/// changes require a serve restart because the spawn factory captures this config once;
/// hot-reload does not re-read it.
fn resolve_worktree_runtime_cfg(
    cfg: &RegistryConfig,
) -> Result<Option<WorktreeRuntimeCfg>, String> {
    let Some((root, allowed_root)) = worktree_runtime_parts(cfg)? else {
        return Ok(None);
    };
    std::fs::create_dir_all(&root).map_err(|e| format!("[worktrees] root {root:?}: {e}"))?;
    Ok(Some(WorktreeRuntimeCfg {
        enabled: true,
        root,
        allowed_root: Some(allowed_root),
    }))
}

fn build_workflow_admission(
    cfg: &RegistryConfig,
    registry: Arc<dyn bridge_core::ports::AgentRegistry>,
    owner_config_path: &Path,
    worktree_cfg: Option<&WorktreeRuntimeCfg>,
    extra_forbidden_roots: &[PathBuf],
    extra_forbidden_files: &[PathBuf],
) -> Result<Arc<bridge_workflow::admission::WorkflowAdmissionV1>, BoxError> {
    let launch = std::env::current_dir()
        .map_err(|error| format!("workflow admission: launch cwd unavailable: {error}"))?;
    let launch_cwd = bridge_core::SessionCwd::parse(&launch.to_string_lossy())
        .map_err(|error| format!("workflow admission: invalid launch cwd: {error:?}"))?;
    let checkout_planner: Arc<dyn bridge_workflow::admission::WorkflowCheckoutPlannerV1> =
        match worktree_cfg {
            Some(runtime) if runtime.enabled => Arc::new(
                bridge_worktree::workflow_planner::WorktreeCheckoutPlannerV1::new(
                    runtime.root.clone(),
                    runtime
                        .allowed_root
                        .clone()
                        .ok_or("workflow admission: enabled worktrees require allowed_cwd_root")?,
                    owner_config_path.to_path_buf(),
                    Arc::new(bridge_worktree::host_git::HostGitWorktree::new()),
                ),
            ),
            _ => Arc::new(bridge_workflow::admission::DirectWorkflowCheckoutPlannerV1),
        };

    let provider_effect_key_path = cfg.provider_effect_key_path()?;
    let provider_effect_key = match provider_effect_key_path.as_ref() {
        Some(path) => {
            let config_base = owner_config_path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let mut forbidden_roots = extra_forbidden_roots.to_vec();
            forbidden_roots.push(launch.clone());
            if let Some(root) = cfg.allowed_cwd_root.as_deref() {
                let root = PathBuf::from(root);
                if root.is_absolute() {
                    forbidden_roots.push(root);
                }
            }
            if let Some(runtime) = worktree_cfg {
                forbidden_roots.push(PathBuf::from(&runtime.root));
            }
            for agent in &cfg.agents {
                if let Some(sandbox) = &agent.sandbox {
                    for volume in &sandbox.volumes {
                        if let Some(host) = volume.split(':').next().filter(|host| !host.is_empty())
                        {
                            let host = PathBuf::from(host);
                            if host.is_absolute() {
                                forbidden_roots.push(host);
                            }
                        }
                    }
                }
            }
            let mut forbidden_files = cfg
                .store
                .iter()
                .map(|store| {
                    let path = PathBuf::from(&store.path);
                    if path.is_absolute() {
                        path
                    } else {
                        config_base.join(path)
                    }
                })
                .collect::<Vec<_>>();
            forbidden_files.extend_from_slice(extra_forbidden_files);
            Some(Arc::new(config::load_provider_effect_key_file(
                path,
                &forbidden_roots,
                &forbidden_files,
            )?))
        }
        None => None,
    };

    let admission = bridge_workflow::admission::WorkflowAdmissionV1::new(
        registry,
        checkout_planner,
        launch_cwd,
        provider_effect_key,
    );
    let admission = match provider_effect_key_path {
        Some(path) => admission.with_provider_effect_key_path(path),
        None => admission,
    };
    Ok(Arc::new(admission))
}

fn batch_runtime(
    cfg: &RegistryConfig,
    observer: Arc<dyn bridge_core::ports::Observer>,
) -> Result<Option<bridge_coordinator::BatchRuntime>, config::ConfigError> {
    Ok(cfg.batch_config()?.map(|batch| {
        bridge_coordinator::BatchRuntime::new(
            batch.max_concurrent,
            batch.default_concurrency,
            observer,
        )
    }))
}

fn turn_log_observer_enabled(
    metrics_cfg: &config::MetricsConfig,
    traces_cfg: &config::TracesConfig,
) -> bool {
    traces_cfg.enabled || (metrics_cfg.enabled && metrics_cfg.turn_log)
}

/// #10 slice 7 (refinement b): the ONE Coordinator construction shape, shared by the
/// `serve` and `mcp` entry points. They differ ONLY in `allowed_cwd_root` — serve passes
/// `None` (the wire cwd-gate stays on the adapter's `Option<String>` root; wiring the real
/// root into the Coordinator is a deferred follow-up), mcp passes the parsed root — so that
/// stays a parameter. Both wire the SAME session_manager / executor / stores / registry /
/// policy / batch plus the interactive-permission registry.
#[allow(clippy::too_many_arguments)]
fn build_coordinator(
    cfg: &RegistryConfig,
    budget_policy: Option<Arc<bridge_core::governance::BudgetPolicyV1>>,
    billing: Arc<dyn bridge_core::accounting::BillingIdentityProviderV1>,
    session_manager: Arc<bridge_coordinator::session_manager::SessionManager>,
    executor: Arc<bridge_workflow::executor::WorkflowExecutor>,
    wf_map: std::collections::HashMap<
        bridge_core::ids::WorkflowId,
        Arc<bridge_workflow::graph::WorkflowGraph>,
    >,
    task_store: Arc<dyn bridge_core::task_store::TaskStore>,
    session_store: Arc<dyn bridge_core::ports::SessionStore>,
    policy: Arc<dyn PolicyEngine>,
    registry: Arc<dyn AgentRegistry>,
    clock: Arc<dyn bridge_coordinator::clock::Clock>,
    allowed_cwd_root: Option<bridge_core::session_cwd::SessionCwd>,
    batch: Option<bridge_coordinator::BatchRuntime>,
    observer: Arc<dyn bridge_core::ports::Observer>,
    resume_cap: u32,
    trace_refs_enabled: bool,
    max_task_turns: usize,
    workflow_history: Result<
        Arc<dyn bridge_core::workflow_history::WorkflowHistoryStore>,
        bridge_core::workflow_history::LedgerUnavailableReason,
    >,
    workflow_admission: Arc<bridge_workflow::admission::WorkflowAdmissionV1>,
    perm_registry: Arc<PermissionRegistry>,
    warm_idle_ttl_secs: u64,
) -> Result<Arc<bridge_coordinator::Coordinator>, config::ConfigError> {
    let chains = cfg.fallback_chains_v1()?;
    let accounting = bridge_core::accounting::AccountingV1 {
        billing: Some(billing),
        budget_policy,
        ..bridge_core::accounting::AccountingV1::new(task_store.clone())
    };
    let coordinator = Arc::new(
        bridge_coordinator::Coordinator::new(
            session_manager,
            Some(executor),
            Arc::new(wf_map),
            task_store,
            session_store,
            policy,
            registry,
            clock,
            allowed_cwd_root,
            batch,
            observer,
            resume_cap,
        )
        .with_accounting(accounting)
        .with_mcp_fallback(chains)
        .with_trace_refs_config(trace_refs_enabled, max_task_turns)
        .with_workflow_history(workflow_history)
        .with_workflow_admission(workflow_admission)
        .with_permission_registry(perm_registry),
    );
    // Policy installation must finish before any background task can lock the session table.
    start_session_reaper(&coordinator, warm_idle_ttl_secs);
    Ok(coordinator)
}

#[cfg(test)]
thread_local! {
    static REAPER_START_POLICIES: std::cell::RefCell<Vec<bool>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn start_session_reaper(coordinator: &Arc<bridge_coordinator::Coordinator>, ttl_secs: u64) {
    #[cfg(test)]
    REAPER_START_POLICIES
        .with(|policies| policies.borrow_mut().push(coordinator.has_budget_policy()));
    let sm = coordinator.session_manager.clone();
    let period = Duration::from_secs(ttl_secs.clamp(1, 30));
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(period);
        loop {
            ticker.tick().await;
            sm.reap_idle().await;
        }
    });
}

#[cfg(test)]
mod governed_startup_tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn policy_installation_precedes_reaper_registration() {
        for caps in [
            "",
            "[[governance.rules]]\nid='request'\nselector='each_request'\nlimits={turns=1}\n",
        ] {
            REAPER_START_POLICIES.with(|policies| policies.borrow_mut().clear());
            let startup = governance_config::served_startup(&format!(
                "default='a'\n[[agents]]\nid='a'\ncmd='never-spawn'\n[server]\n{caps}"
            ))
            .unwrap();
            let spawn: SpawnFn =
                Arc::new(|_| Box::pin(async { panic!("startup must not spawn an adapter") }));
            let registry: Arc<dyn AgentRegistry> =
                Arc::new(Registry::new(startup.snapshot, spawn).unwrap());
            let store = Arc::new(SqliteStore::open_in_memory().unwrap());
            let clock: Arc<dyn bridge_coordinator::clock::Clock> =
                Arc::new(bridge_coordinator::clock::SystemClock);
            let manager = Arc::new(
                bridge_coordinator::session_manager::SessionManager::new_with_clock(
                    registry.clone(),
                    Duration::from_secs(1),
                    clock.clone(),
                ),
            );
            let executor = Arc::new(bridge_workflow::executor::WorkflowExecutor::new(
                registry.clone(),
            ));
            let dir = tempfile::tempdir().unwrap();
            let admission = Arc::new(bridge_workflow::admission::WorkflowAdmissionV1::new(
                registry.clone(),
                Arc::new(bridge_workflow::admission::DirectWorkflowCheckoutPlannerV1),
                bridge_core::SessionCwd::parse(dir.path().to_str().unwrap()).unwrap(),
                None,
            ));
            let coordinator = build_coordinator(
                &startup.config,
                startup.policy,
                startup.config.billing_provider_v1().unwrap(),
                manager,
                executor,
                Default::default(),
                store.clone(),
                store.clone(),
                make_policy(&startup.config.server),
                registry,
                clock,
                None,
                None,
                Arc::new(bridge_observ::NoopObserver),
                3,
                false,
                512,
                Ok(store),
                admission,
                PermissionRegistry::new(),
                1,
            )
            .unwrap();
            // This synchronous witness is recorded at the production spawn seam, before the
            // initial reaper tick can race any session-table access on the second worker.
            REAPER_START_POLICIES
                .with(|policies| assert_eq!(*policies.borrow(), vec![!caps.is_empty()]));
            tokio::task::yield_now().await;
            assert_eq!(coordinator.has_budget_policy(), !caps.is_empty());
            assert!(!coordinator.session_manager.has_live_contexts().await);
        }
    }
}

fn validate_worktree_runtime_cfg(cfg: &RegistryConfig) -> Result<(), String> {
    let _ = worktree_runtime_parts(cfg)?;
    Ok(())
}

/// Static container preflight can fail before an ACP backend exists. In that one case the composition
/// root owns the missing spawn lifecycle pair so the typed failure is represented in the same observer
/// stream as the enclosing registry resolve. Once preflight succeeds, the ACP backend remains the sole
/// owner of spawn observation.
async fn observe_static_container_spawn_failure(
    observer: &Arc<dyn bridge_core::ports::DiagnosticObserver>,
    failure: &bridge_core::diagnostics::FailureDiagnostic,
) -> Result<(), BridgeError> {
    use bridge_core::diagnostics::{
        DiagnosticEvent, DiagnosticRedactor, PersistedPhaseTransition,
        PersistedPhaseTransitionInput, PhaseStatus,
    };

    for (status, event_failure) in [
        (PhaseStatus::Started, None),
        (PhaseStatus::Failed, Some(failure.clone())),
    ] {
        let transition = PersistedPhaseTransition::build(
            PersistedPhaseTransitionInput {
                phase: bridge_core::diagnostics::DiagnosticPhase::Spawn,
                status,
                at_ms: bridge_core::diagnostics::diagnostic_timestamp_ms(),
                operation: None,
                code: None,
                auth: None,
            },
            &DiagnosticRedactor::default(),
        )
        .map_err(|_| BridgeError::InvalidStateTransition)?;
        let event = DiagnosticEvent::new(transition, event_failure)
            .map_err(|_| BridgeError::InvalidStateTransition)?;
        observer.record(event).await?;
    }
    Ok(())
}

/// The production observer-aware spawn factory (Acp compose-or-raw / Api / ContainerRw arms) — shared by
/// run-workflow and the `implement` subcommand so their registry builds can't drift.
/// `owner_config_path` seeds the ContainerRw owner token. R2b2b consumes the observer in ACP; R2b3
/// completes API and ContainerRw observation through the same ownership path.
#[derive(Clone, Debug)]
pub(crate) struct HostProcessCwd {
    pub(crate) pinned_directory: Arc<std::fs::File>,
    pub(crate) acp_session_cwd: PathBuf,
    pub(crate) retain_descriptor_after_exec: bool,
}

impl HostProcessCwd {
    fn raw_fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd as _;
        self.pinned_directory.as_raw_fd()
    }
}

fn make_spawn_fn(
    policy_for_spawn: Arc<dyn bridge_core::ports::PolicyEngine>,
    owner_config_path: PathBuf,
    run: bridge_core::run_identity::RunHandle,
    permission_registry: Option<Arc<PermissionRegistry>>,
    perm_timeout_ms: u64,
    worktree_cfg: Option<WorktreeRuntimeCfg>,
    host_process_cwd: Option<HostProcessCwd>,
) -> BoundObservedSpawnFn {
    make_spawn_fn_with_liveness_board(
        policy_for_spawn,
        owner_config_path,
        run,
        permission_registry,
        perm_timeout_ms,
        worktree_cfg,
        host_process_cwd,
        None,
    )
}

/// [`make_spawn_fn`] whose ACP backends (direct and `container_rw`) register their in-flight
/// turns on `liveness_board`, for the client heartbeat.
#[allow(clippy::too_many_arguments)]
fn make_spawn_fn_with_liveness_board(
    policy_for_spawn: Arc<dyn bridge_core::ports::PolicyEngine>,
    owner_config_path: PathBuf,
    run: bridge_core::run_identity::RunHandle,
    permission_registry: Option<Arc<PermissionRegistry>>,
    perm_timeout_ms: u64,
    worktree_cfg: Option<WorktreeRuntimeCfg>,
    host_process_cwd: Option<HostProcessCwd>,
    liveness_board: Option<Arc<bridge_core::turn_liveness::TurnLivenessBoard>>,
) -> BoundObservedSpawnFn {
    Arc::new(move |entry: Arc<AgentEntry>, bound_effect, observer| {
        let policy = Arc::clone(&policy_for_spawn);
        let owner_config_path = owner_config_path.clone();
        let run = run.clone();
        let permission_registry = permission_registry.clone();
        let worktree_cfg = worktree_cfg.clone();
        let host_process_cwd = host_process_cwd.clone();
        let liveness_board = liveness_board.clone();
        Box::pin(async move {
            // Ordinary host children inherit the bridge cwd; AcpConfig.cwd is their ACP session cwd.
            // Guarded fallback instead composes every cwd-derived input from the pinned object's stable
            // absolute path, then fchdirs the child to that object. Never dereference entry cwd aliases
            // after the fallback guard has authorized the separate trusted-repo descriptor.
            use bridge_core::domain::AgentKind;
            if let Some(pinned) = host_process_cwd.as_ref() {
                if !matches!(entry.kind, AgentKind::Acp) || entry.sandbox.is_some() {
                    return Err(BridgeError::ConfigInvalid {
                        reason: "pinned host cwd can only be applied to an unsandboxed ACP target"
                            .into(),
                    });
                }
                if !pinned.acp_session_cwd.is_absolute() {
                    return Err(BridgeError::ConfigInvalid {
                        reason: "pinned host ACP cwd must be absolute".into(),
                    });
                }
            }
            if let Some(effect) = bound_effect.as_deref() {
                if matches!(
                    effect.frozen().checkout,
                    bridge_core::execution_policy::FrozenCheckoutEffectV1::Worktree { .. }
                ) {
                    let Some(runtime) = worktree_cfg.as_ref().filter(|runtime| runtime.enabled)
                    else {
                        return Err(BridgeError::ConfigMismatch {
                            field: "bound worktree configuration",
                        });
                    };
                    if entry.kind != AgentKind::Acp || entry.sandbox.is_some() {
                        return Err(BridgeError::ConfigMismatch {
                            field: "bound worktree backend kind",
                        });
                    }
                    let cfg = bridge_worktree::provider_path::WorktreeConfig {
                        root: runtime.root.clone(),
                        owner: worktree_owner(&owner_config_path, entry.id.as_str()),
                        run: run.instance_id.clone(),
                    };
                    bridge_worktree::provider_path::validate_bound_worktree(
                        &cfg,
                        &runtime.allowed_root,
                        &effect.frozen().checkout,
                    )?;
                }
            }
            let cwd = match (host_process_cwd.as_ref(), bound_effect.as_ref()) {
                (Some(_), Some(_)) => {
                    return Err(BridgeError::ConfigMismatch {
                        field: "guarded_bound_provider_effect",
                    });
                }
                (Some(pinned), None) => pinned.acp_session_cwd.clone(),
                (None, Some(effect)) => {
                    PathBuf::from(effect.frozen().effect.effective_session_cwd.as_str())
                }
                (None, None) => {
                    let resolved = resolve_static_session_cwd(
                        entry.session_cwd.as_deref(),
                        entry.cwd.as_deref(),
                    );
                    let p = PathBuf::from(&resolved);
                    if p.is_absolute() {
                        p
                    } else {
                        std::env::current_dir()
                            .map_err(|e| BridgeError::ConfigInvalid {
                                reason: format!("cwd: {e}"),
                            })?
                            .join(p)
                    }
                }
            };
            match entry.kind {
                AgentKind::Acp => {
                    // Compose-or-raw + the `:ro` reaper via the shared helper (both factories agree).
                    let inputs = if host_process_cwd.is_some() {
                        acp_spawn_inputs_with_cwd_binding(
                            &entry,
                            cwd,
                            &owner_config_path,
                            &run,
                            true,
                            None,
                        )
                    } else if let Some(effect) = bound_effect.as_deref() {
                        acp_spawn_inputs_bound(&entry, cwd, &owner_config_path, &run, effect)
                    } else {
                        acp_spawn_inputs(&entry, cwd, &owner_config_path, &run)
                    };
                    let (program, argv, mut acp) = match inputs {
                        Ok(inputs) => inputs,
                        Err(error) => {
                            if let BridgeError::AgentFailure { diagnostic } = &error {
                                if diagnostic.failed_phase()
                                    == bridge_core::diagnostics::DiagnosticPhase::Spawn
                                    && diagnostic.class().is_container_fallback_class()
                                {
                                    observe_static_container_spawn_failure(&observer, diagnostic)
                                        .await?;
                                }
                            }
                            return Err(error);
                        }
                    };
                    if let Some(pinned) = host_process_cwd.as_ref() {
                        acp.cwd = pinned.acp_session_cwd.clone();
                    }
                    acp.liveness_board = liveness_board;
                    let argv_ref: Vec<&str> = argv.iter().map(String::as_str).collect();
                    let controller = acp
                        .container
                        .as_ref()
                        .map(bridge_acp::acp_backend::ContainerReap::production_controller);
                    let mut be = bridge_acp::acp_backend::AcpBackend::spawn_observed_with_container_controller_and_pinned_cwd(
                        &program,
                        &argv_ref,
                        acp,
                        observer,
                        controller,
                        host_process_cwd.as_ref().map(HostProcessCwd::raw_fd),
                        host_process_cwd
                            .as_ref()
                            .is_some_and(|cwd| cwd.retain_descriptor_after_exec),
                    )
                    .await?
                    .with_policy(policy);
                    if let Some(reg) = permission_registry.clone() {
                        be = be
                            .with_permission_registry(reg)
                            .with_permission_timeout_ms(perm_timeout_ms);
                    }
                    let inner = Arc::new(be) as Arc<dyn bridge_core::ports::AgentBackend>;
                    match &worktree_cfg {
                        Some(wc) if wc.enabled => {
                            let prov = Arc::new(bridge_worktree::host_git::HostGitWorktree::new());
                            let wcfg = bridge_worktree::provider_path::WorktreeConfig {
                                root: wc.root.clone(),
                                owner: worktree_owner(&owner_config_path, entry.id.as_str()),
                                run: run.instance_id.clone(),
                            };
                            let identity = bridge_worktree::backend::WorktreeIdentity {
                                run_id: run.instance_id.clone(),
                                host: run.host.clone(),
                                lease: run.lease.clone(),
                            };
                            Ok(Arc::new(bridge_worktree::backend::WorktreeBackend::new(
                                inner,
                                prov,
                                wcfg,
                                wc.allowed_root.clone(),
                                identity,
                            ))
                                as Arc<dyn bridge_core::ports::AgentBackend>)
                        }
                        _ => Ok(inner),
                    }
                }
                AgentKind::Api => {
                    let base_url = entry.base_url.clone().ok_or(BridgeError::ConfigInvalid {
                        reason: format!("api agent {} missing base_url", entry.id.as_str()),
                    })?;
                    let mut api_cfg = bridge_api::ApiConfig::new(base_url);
                    api_cfg.model = entry.model.clone();
                    api_cfg.api_key_env = entry.api_key_env.clone();
                    // R2f1b slice 3c2 threads the route but deliberately leaves
                    // production V3 activation to slice 4.
                    api_cfg.resource_flight_route_v3 = None;
                    let be = bridge_api::ApiBackend::new(api_cfg).with_policy(policy);
                    Ok(Arc::new(be) as Arc<dyn bridge_core::ports::AgentBackend>)
                }
                AgentKind::ContainerRw => {
                    let owner = {
                        let sb = entry.sandbox.as_ref().ok_or(BridgeError::ConfigInvalid {
                            reason: format!(
                                "container_rw agent {} requires sandbox",
                                entry.id.as_str()
                            ),
                        })?;
                        container_owner(&owner_config_path, &sb.mount, entry.id.as_str())
                    };
                    let mut ccfg = container_rw_cfg_from_entry(&entry, &run)?;
                    ccfg.liveness_board = liveness_board;
                    let cspawn: Arc<dyn bridge_container::ContainerSpawn> =
                        Arc::new(AcpContainerSpawn {
                            policy: Arc::clone(&policy),
                            permission_registry: permission_registry.clone(),
                            perm_timeout_ms,
                        });
                    let be = bridge_container::ContainerRwBackend::new(ccfg, cspawn, owner).await?;
                    Ok(Arc::new(be) as Arc<dyn bridge_core::ports::AgentBackend>)
                }
            }
        })
    })
}

fn make_policy(server: &ServerConfig) -> Arc<dyn PolicyEngine> {
    match server.permission_policy.as_deref() {
        Some("defer") => Arc::new(DeferPolicy),
        _ => Arc::new(AutoPolicy),
    }
}

fn permission_timeout_ms(server: &ServerConfig) -> u64 {
    server.permission_timeout_ms.unwrap_or(120_000)
}

/// Parse `a2a-bridge run-workflow <id> --input <file|-> [--out <file>] [--config <path>]`
/// from a raw args iterator (skipping the binary name at position 0 and the
/// subcommand name at position 1).
const RUN_WORKFLOW_USAGE: &str = "\
usage: a2a-bridge run-workflow <workflow-id> --input <file|-> [--session-cwd <repo>] [--config <path>] [--silence-cutoff <secs|off>] [--out <file>] [--strict-brief] [--heartbeat-secs <n> | --no-heartbeat]
       a2a-bridge run-workflow --serve [--url <url>] --context <context-id> <workflow-id> --input <file|-> [--session-cwd <repo>] [--out <file>] [--strict-brief] [--heartbeat-secs <n> | --no-heartbeat]
  <workflow-id>   design | code-review | spec-review | plan-review | … (whatever your --config defines)
  --input <file|-> the typed task-spec markdown the workflow acts on (required; '-' reads stdin)
  --session-cwd   the repo the agents read/work in (per-request cwd; without it they use the launch cwd)
  --config <path> registry config (default: ./a2a-bridge.toml)
  --silence-cutoff <secs|off>  end a node turn after this many whole seconds without agent activity
                  (at most 30 days; 'off' or 0 disables); beats the workflow's silence_cutoff
  --serve         call a running a2a-bridge serve via SendStreamingMessage instead of local execution
  --url <url>     serve URL for --serve (default: http://127.0.0.1:8080)
  --context       warm workflow parent context id for --serve (required with --serve)
  --out <file>    write the terminal node's output here (default: stdout)
  --strict-brief abort before spawning/contacting serve when brief lint reports a VIOLATION
  --heartbeat-secs <n>  print a [heartbeat] line on stderr every n seconds while the run is in
                  flight (default 60, or A2A_BRIDGE_HEARTBEAT_SECS; 0 disables)
  --no-heartbeat  no heartbeat
  --usage-config <path> | --usage-store <absolute-path>  select a local reporting ledger for --serve";

#[allow(clippy::type_complexity)]
fn parse_run_workflow_args(
    args: &[String],
) -> Result<
    (
        String,
        PathBuf,
        Option<PathBuf>,
        PathBuf,
        Option<String>,
        bool,
        String,
        Option<String>,
        bool,
        Option<bridge_core::turn_liveness::LivenessOverrideV1>,
    ),
    BoxError,
> {
    let mut positionals: Vec<String> = Vec::new();
    let mut input: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut config: Option<PathBuf> = None;
    let mut silence_cutoff = None;
    // The per-request ACP session cwd (the writable target for a container_rw agent, or the repo a
    // reader works in). Without it, run-workflow agents run in the LAUNCH cwd, not the target repo.
    let mut session_cwd: Option<String> = None;
    let mut serve = false;
    let mut url = "http://127.0.0.1:8080".to_string();
    let mut url_explicit = false;
    let mut context: Option<String> = None;
    let mut strict_brief = false;
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--serve" => {
                serve = true;
                idx += 1;
            }
            "--strict-brief" => {
                strict_brief = true;
                idx += 1;
            }
            "--input" => {
                idx += 1;
                input = Some(PathBuf::from(
                    args.get(idx)
                        .ok_or("run-workflow: --input requires a value")?,
                ));
                idx += 1;
            }
            "--out" => {
                idx += 1;
                out = Some(PathBuf::from(
                    args.get(idx)
                        .ok_or("run-workflow: --out requires a value")?,
                ));
                idx += 1;
            }
            "--config" => {
                idx += 1;
                config = Some(PathBuf::from(
                    args.get(idx)
                        .ok_or("run-workflow: --config requires a value")?,
                ));
                idx += 1;
            }
            "--session-cwd" => {
                idx += 1;
                session_cwd = Some(
                    args.get(idx)
                        .ok_or("run-workflow: --session-cwd requires a value")?
                        .clone(),
                );
                idx += 1;
            }
            "--silence-cutoff" => {
                idx += 1;
                silence_cutoff = Some(parse_silence_cutoff_flag(
                    args.get(idx)
                        .ok_or("run-workflow: --silence-cutoff requires a value")?,
                )?);
                idx += 1;
            }
            "--url" => {
                idx += 1;
                url_explicit = true;
                url = args
                    .get(idx)
                    .ok_or("run-workflow: --url requires a value")?
                    .clone();
                idx += 1;
            }
            "--context" => {
                idx += 1;
                context = Some(
                    args.get(idx)
                        .ok_or("run-workflow: --context requires a value")?
                        .clone(),
                );
                idx += 1;
            }
            other if other.starts_with("--") => {
                return Err(
                    format!("run-workflow: unknown flag {other:?}\n{RUN_WORKFLOW_USAGE}").into(),
                );
            }
            other => {
                positionals.push(other.to_string());
                idx += 1;
            }
        }
    }
    if positionals.len() != 1 {
        return Err(format!(
            "run-workflow: expected exactly one <workflow-id>, got {}\n{RUN_WORKFLOW_USAGE}",
            positionals.len()
        )
        .into());
    }
    let workflow_id = positionals.remove(0);
    if context.is_some() && !serve {
        return Err("run-workflow: --context requires --serve".into());
    }
    if url_explicit && !serve {
        return Err("run-workflow: --url requires --serve".into());
    }
    if serve && context.is_none() {
        return Err("run-workflow: --serve requires --context".into());
    }
    if serve && config.is_some() {
        return Err("run-workflow: --config cannot be used with --serve".into());
    }
    if serve && silence_cutoff.is_some() {
        return Err("run-workflow: --silence-cutoff cannot be used with --serve".into());
    }
    let input = input.ok_or_else(|| {
        format!("run-workflow: --input <file|-> is required\n{RUN_WORKFLOW_USAGE}")
    })?;
    let config = config.unwrap_or_else(|| PathBuf::from(CONFIG_PATH));
    Ok((
        workflow_id,
        input,
        out,
        config,
        session_cwd,
        serve,
        url,
        context,
        strict_brief,
        silence_cutoff,
    ))
}

/// `--silence-cutoff <secs|off>`: `off`, or whole seconds through the shared checked parser
/// (`0` is off as well).
fn parse_silence_cutoff_flag(
    value: &str,
) -> Result<bridge_core::turn_liveness::LivenessOverrideV1, BoxError> {
    use bridge_core::turn_liveness::{parse_liveness_secs_v1, LivenessOverrideV1};
    if value == "off" {
        return Ok(LivenessOverrideV1::Off);
    }
    let secs = value.parse::<u64>().map_err(|_| {
        format!("run-workflow: --silence-cutoff expects whole seconds or \"off\", got {value:?}")
    })?;
    Ok(parse_liveness_secs_v1(secs)
        .map_err(|error| format!("run-workflow: --silence-cutoff {value}: {error}"))?)
}

// ---------------------------------------------------------------------------
// `implement` subcommand (Slice B2b-1)
// ---------------------------------------------------------------------------

enum ImplementMode {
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
enum LangArg {
    Auto,
    Explicit(String),
    None,
}

struct ImplementArgs {
    mode: ImplementMode,
    config: PathBuf,
    /// `--merge`: after the run, land an Approved result into source_repo (ADR-0027). Approved-only sugar.
    merge: bool,
    /// `--onto <branch>`: the merge target (when `--merge`); else `[merge].target_ref` / `base_ref`.
    onto: Option<String>,
    /// `--depth auto|light|standard|thorough`: None means use `[review].default_depth`.
    depth: Option<review::Depth>,
    /// `--lang auto|none|<id>`: language profile selection for warm+verify.
    lang: LangArg,
    /// `--strict-brief`: abort before clone/spawn when lint reports VIOLATION.
    strict_brief: bool,
}

const IMPLEMENT_USAGE: &str = "\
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

fn parse_implement_args(args: &[String]) -> Result<ImplementArgs, BoxError> {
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
async fn drain_review(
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
fn resolve_impl_identity(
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

fn select_profile(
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
fn resume_lang_arg(resolved_lang: &Option<String>) -> LangArg {
    match resolved_lang.as_deref() {
        None => LangArg::Auto,
        Some("none") => LangArg::None,
        Some(id) => LangArg::Explicit(id.to_string()),
    }
}

/// Capture command diagnostics together, but keep cache helper protocols on stdout only.
fn docker_runner(program: &str, argv: &[String]) -> std::io::Result<(i32, String)> {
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
fn run_verify_step(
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
fn warm_lsp_deps_step(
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
fn missing_runtimes(
    runtimes: &std::collections::BTreeSet<String>,
    probe: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    runtimes.iter().filter(|rt| !probe(rt)).cloned().collect()
}

/// Production probe: `<runtime> info` exits 0 within a bound. BOUNDED so a wedged probe (half-started
/// `podman machine`) can't hang startup — on timeout it kills the child and reports "unavailable" (a warn,
/// not enforcement). Only ever invoked on an ALLOWLISTED runtime (see `preflight_runtimes`), never on a
/// config-named binary the allowlist would reject.
fn runtime_responds(runtime: &str) -> bool {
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
fn preflight_runtimes(
    snapshot: &bridge_core::domain::RegistrySnapshot,
    verify_runtime: Option<&str>,
) {
    let runtimes = runtimes_to_probe(snapshot, verify_runtime);
    for rt in missing_runtimes(&runtimes, &runtime_responds) {
        tracing::warn!(
            runtime = %rt,
            "configured container runtime '{rt}' did not respond to `{rt} info` — is it installed and (for podman) is `podman machine` started?"
        );
    }
}

/// The runtimes preflight may probe: the distinct sandbox runtimes (+ an optional already-gated verify
/// runtime), RESTRICTED to the allowlist. PURE — the security boundary (never probe a non-allowlisted,
/// config-named binary) is unit-tested here.
fn runtimes_to_probe(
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
fn variant_or_fallback(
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
fn review_sizing_diff_args(base_sha: &str, head_sha: &str) -> Vec<String> {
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
fn resolve_resume_depth(flag: Option<review::Depth>, checkpoint: Option<&str>) -> review::Depth {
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
async fn run_review_step(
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
fn direct_diagnostic_observer() -> Arc<dyn bridge_core::ports::DiagnosticObserver> {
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
fn last_agent_message(clone: &std::path::Path) -> Option<String> {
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
fn report_agent_reply(clone: &std::path::Path) {
    match last_agent_message(clone) {
        Some(message) => eprintln!("[implement] agent's last message:\n{message}"),
        None => eprintln!(
            "[implement] no agent message recovered from {}",
            clone.join(".git/a2a-bridge/codex-sessions").display()
        ),
    }
}

async fn run_direct_implement_turn(
    runner: &dyn turn::TurnRunner,
    session: &bridge_core::ids::SessionId,
    parts: Vec<bridge_core::domain::Part>,
    telemetry: &ImplementAttemptTelemetry,
) -> bool {
    run_implement_turn(runner, session, parts, telemetry, "implement_edit").await
}

async fn run_implement_turn(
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

struct ImplementAttemptTelemetry {
    factory: bridge_core::attempt_activity::AttemptTelemetrySinkFactory,
    next_generation: std::sync::Mutex<u64>,
    accounting: Option<(
        bridge_core::accounting::AccountingV1,
        bridge_core::ids::AttemptIdentity,
    )>,
    warm_accounting: std::sync::Mutex<Option<turn::WarmTurnAccountingV1>>,
    accounting_failures: std::sync::Mutex<Vec<bridge_core::translator::AccountingFailureV1>>,
}

impl ImplementAttemptTelemetry {
    fn new(attempt_id: &str) -> Arc<Self> {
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
    fn admit(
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

    fn recorder(&self) -> Arc<dyn bridge_core::attempt_activity::AttemptRecorder> {
        self.factory.recorder()
    }

    fn evidence(&self) -> Arc<bridge_core::terminal_evidence::WorkflowTurnEvidenceCollector> {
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

fn push_custody_checkpoint(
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

struct ProdEffects<'a> {
    verify_cfg: &'a Option<Result<verify::VerifyConfig, config::ConfigError>>,
    profile: Option<&'a bridge_core::profile::LanguageProfile>,
    review_cfg: &'a Option<Result<config::ReviewConfig, config::ConfigError>>,
    wf_map: &'a std::collections::HashMap<
        bridge_core::ids::WorkflowId,
        std::sync::Arc<bridge_workflow::graph::WorkflowGraph>,
    >,
    executor: &'a bridge_workflow::executor::WorkflowExecutor,
    /// B2b-3c: the warm turn runner + its ONE stable session — fix turns continue it (not the executor).
    runner: &'a dyn turn::TurnRunner,
    impl_session: &'a bridge_core::ids::SessionId,
    /// The fix node's prompt template (rendered with `{{input}}`); `None` ⇒ fix is never called.
    fix_template: Option<String>,
    clone_cwd: &'a bridge_core::SessionCwd,
    repo: &'a std::path::Path,
    task: &'a str,
    base_sha: &'a str,
    task_id: &'a str,
    telemetry: Arc<ImplementAttemptTelemetry>,
    repository_ordinal: u64,
    last_head_sha: Option<String>,
    /// Adaptive review depth: Auto = size-based; Forced overrides the auto-selection.
    depth: review::Depth,
    /// F-1 item 1: the run identity + STABLE owner token (from `verify_sweep_target` — keyed on the
    /// source repo, never the per-run clone) verify containers are named/labeled with. `owner` is what
    /// lets a SIGKILLed bridge's verify orphan be found by the NEXT process's `recover_orphans`;
    /// `RunEndGuard` only covers THIS process's own clean-exit/panic path.
    run: &'a bridge_core::run_identity::RunHandle,
    verify_owner: &'a str,
    custody_cfg: &'a bridge_controller::custody_push::CustodyConfig,
    evidence_cfg: &'a bridge_controller::evidence::EvidenceConfig,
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

struct WarmImpl {
    warm: Arc<dyn bridge_core::ports::AgentBackend>,
    rebuild: Arc<dyn resilient::WarmRebuild>,
    impl_session: bridge_core::ids::SessionId,
    session_spec: bridge_core::domain::SessionSpec,
    edit_template: String,
    fix_template: Option<String>,
}

struct ContainerWarmRebuild {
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
fn apply_lsp_env(specs: &mut [bridge_core::mcp::McpServerSpec], env: &[(String, String)]) {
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
fn drop_lsp(specs: &mut Vec<bridge_core::mcp::McpServerSpec>) {
    specs.retain(|s| s.name != "lsp");
}

/// Inject the selected language profile's in-container LSP nav into a `container_rw` agent's `mcp` + sandbox
/// `volumes`: the profile's Lsp env (e.g. `CARGO_HOME=/cargo`, `CARGO_NET_OFFLINE=true`), the warmed dep
/// cache mount at `/cargo` (RO; only when `warm_cache_vol` is `Some` — i.e. the warm fetch succeeded), and a
/// writable per-repo target cache at `/lsp-target` (keyed on the SOURCE repo so it is reused, not leaked per
/// run). `profile == None` (`--lang none`) drops the lsp server. Shared by `build_warm_impl` (implement) and
/// the `run-workflow` pre-mutation so the two per-turn flows can't drift.
fn apply_warm_lsp(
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
fn apply_agent_session_capture(volumes: &mut Vec<String>, clone_cwd: &bridge_core::SessionCwd) {
    let host_dir = std::path::Path::new(clone_cwd.as_str())
        .join(".git")
        .join("a2a-bridge")
        .join("codex-sessions");
    if std::fs::create_dir_all(&host_dir).is_err() {
        tracing::warn!(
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
fn apply_warm_writer_env(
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
async fn build_warm_impl(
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
async fn run_warm_loop(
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
fn settle_worktree_run_end<T>(
    guard: Option<&bridge_worktree::sweep::WorktreeRunEndGuard>,
    outcome: T,
) -> T {
    if let Some(guard) = guard {
        guard.settle();
    }
    outcome
}

fn post_landing_custody(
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
async fn merge_after_loop(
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

fn write_implement_task_file(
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
async fn implement_cmd(args: &[String]) -> Result<(), BoxError> {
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
async fn finish_initial_implement_action(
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

fn finalize_implement_terminal(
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

struct RefusedResumeFinalizer {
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

async fn implement_resume_cmd(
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
struct MergeCliArgs {
    id: String,
    config_path: PathBuf,
    onto: Option<String>,
    force: bool,
    mode: merge::MergeMode,
}

fn parse_merge_args(args: &[String]) -> Result<MergeCliArgs, BoxError> {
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

/// Execute the `run-workflow` subcommand.
/// Loads the config, resolves the workflow graph, runs the executor,
/// prints NodeStarted/NodeFinished to stderr and the terminal output to stdout
/// (or `--out <file>`).
fn collect_artifact_text(artifact: &a2a::Artifact) -> String {
    artifact
        .parts
        .iter()
        .filter_map(|part| part.as_text())
        .collect::<Vec<_>>()
        .join("")
}

fn message_text(message: &a2a::Message) -> String {
    message
        .parts
        .iter()
        .filter_map(|part| part.as_text())
        .collect::<Vec<_>>()
        .join("")
}

#[allow(clippy::too_many_arguments)]
async fn run_workflow_serve_client(
    workflow_id: &str,
    input: &str,
    out_path: Option<&Path>,
    url: &str,
    context: &str,
    session_cwd: Option<&str>,
    identity: &bridge_core::ids::AttemptIdentity,
    heartbeat: Option<Duration>,
) -> Result<(), BoxError> {
    let mut metadata = serde_json::Map::new();
    metadata.insert("a2a-bridge.skill".to_string(), workflow_id.into());
    metadata.insert(
        "a2a-bridge.execution_id".to_string(),
        identity.execution_id.as_str().into(),
    );
    metadata.insert(
        "a2a-bridge.attempt_id".to_string(),
        identity.attempt_id.as_str().into(),
    );
    if let Some(cwd) = session_cwd {
        metadata.insert("a2a-bridge.cwd".to_string(), cwd.into());
    }

    // Client-side taskId minting is load-bearing: the server otherwise
    // synthesises the constant stub `task-1`, which collides concurrent
    // `--serve` runs in the durable store.
    let opts = SendOpts {
        context_id: Some(context.to_string()),
        task_id: TaskIdMode::Explicit(identity.execution_id.as_str().to_string()),
        metadata: Some(metadata),
    };
    let parts = [bridge_core::domain::Part { text: input.into() }];

    let reply = A2aClient::loopback(url)
        .send_streaming_with(&parts, opts)
        .await
        .map_err(|e| {
            format!("cannot reach serve at {url} — is `a2a-bridge serve` running? ({e})")
        })?;

    let mut stream = match reply {
        // The server declined to stream and answered with a unary JSON body.
        StreamingReply::Json(v) => {
            if let Some(err) = v.get("error") {
                return Err(format!("run-workflow --serve failed: {err}").into());
            }
            return Err("run-workflow --serve: expected SSE response, got JSON response".into());
        }
        StreamingReply::Events(stream) => stream,
    };

    use futures::StreamExt;
    let mut output = String::new();
    let mut terminal: Option<a2a::TaskState> = None;
    // The served workflow's task id is its execution id; each beat also reports how long ago
    // the last SSE frame arrived.
    let frames = heartbeat::FrameClock::default();
    let beat = heartbeat::spawn_heartbeat(
        heartbeat,
        heartbeat::rpc_poller(url.to_owned(), identity.execution_id.as_str().to_owned()),
        Some(frames.clone()),
    );

    while let Some(event) = stream.next().await {
        frames.frame();
        let event = event.map_err(|e| format!("run-workflow --serve: stream error: {e}"))?;
        let response: a2a::StreamResponse = serde_json::from_str(&event.data)
            .map_err(|e| format!("run-workflow --serve: bad SSE data frame: {e}"))?;
        match response {
            a2a::StreamResponse::ArtifactUpdate(update) => {
                output.push_str(&collect_artifact_text(&update.artifact));
            }
            a2a::StreamResponse::StatusUpdate(update) => {
                eprintln!("[workflow] status {:?}", update.status.state);
                if let Some(message) = &update.status.message {
                    let text = message_text(message);
                    if !text.is_empty() {
                        eprintln!("{text}");
                    }
                }
                if update.status.message.is_none()
                    && matches!(
                        update.status.state,
                        a2a::TaskState::Completed
                            | a2a::TaskState::Failed
                            | a2a::TaskState::Canceled
                    )
                {
                    terminal = Some(update.status.state);
                }
            }
            a2a::StreamResponse::Message(message) => {
                let text = message_text(&message);
                if !text.is_empty() {
                    eprintln!("{text}");
                }
            }
            a2a::StreamResponse::Task(task) => {
                eprintln!("[workflow] task state {:?}", task.status.state);
            }
        }
    }
    drop(beat);

    if let Some(out) = out_path {
        std::fs::write(out, &output)
            .map_err(|e| format!("run-workflow: cannot write output {:?}: {e}", out))?;
    } else {
        print!("{output}");
    }

    match terminal {
        Some(a2a::TaskState::Completed) => Ok(()),
        Some(a2a::TaskState::Failed) | Some(a2a::TaskState::Canceled) => {
            Err("run-workflow --serve: workflow did not complete successfully".into())
        }
        Some(other) => {
            Err(format!("run-workflow --serve: non-terminal final state {other:?}").into())
        }
        None => Err("run-workflow --serve: stream ended without terminal status".into()),
    }
}

/// A local run's heartbeat key: its execution id, never the attempt id its `run_id` and
/// `task_id` carry.
fn local_workflow_observer_key(identity: &bridge_core::ids::AttemptIdentity) -> String {
    identity.execution_id.as_str().to_owned()
}

struct RunWorkflowAttemptTiming {
    telemetry: Arc<bridge_core::attempt_activity::AttemptTelemetrySinkFactory>,
    clock: Arc<dyn bridge_core::attempt_activity::MonotonicClock>,
}

impl RunWorkflowAttemptTiming {
    fn new(attempt_id: impl Into<String>) -> Self {
        let telemetry =
            Arc::new(bridge_core::attempt_activity::AttemptTelemetrySinkFactory::new(attempt_id));
        let clock = telemetry.clock();
        Self { telemetry, clock }
    }

    fn elapsed_ms(&self) -> u64 {
        self.clock.elapsed_ms()
    }

    fn rich_sink_factory(&self) -> Arc<dyn bridge_core::ports::RichEventSinkFactory> {
        self.telemetry.clone()
    }
}

/// Parse an explicit local workflow cwd and, when configured, prove both the original path and
/// the parsed execution path resolve beneath the resolved root. This is intentionally local-only:
/// served and MCP requests retain their existing lexical admission rules.
fn validate_local_session_cwd(
    session_cwd: &Option<String>,
    allowed_cwd_root: Option<&str>,
) -> Result<Option<bridge_core::SessionCwd>, BoxError> {
    let requested_session_cwd = session_cwd
        .as_deref()
        .map(bridge_core::SessionCwd::parse)
        .transpose()
        .map_err(|e| format!("run-workflow: invalid --session-cwd: {e:?}"))?;

    let (Some(_), Some(configured_root)) = (requested_session_cwd.as_ref(), allowed_cwd_root)
    else {
        return Ok(requested_session_cwd);
    };
    let canonical_root = std::fs::canonicalize(configured_root).map_err(|error| {
        format!("run-workflow: configured allowed_cwd_root cannot be resolved: {error}")
    })?;
    // Use the CLI spelling here, before `SessionCwd::parse` folds `..`: resolving
    // `root/symlink/..` after that fold would inspect a different filesystem location.
    let canonical_cwd = std::fs::canonicalize(
        session_cwd
            .as_deref()
            .expect("an explicit requested cwd has its original argument"),
    )
    .map_err(|error| format!("run-workflow: --session-cwd cannot be resolved: {error}"))?;
    if !canonical_cwd.starts_with(&canonical_root) {
        return Err("run-workflow: --session-cwd is outside configured allowed_cwd_root".into());
    }
    // `SessionCwd::parse` lexically folds `..`, which can produce a different location when an
    // earlier component is a symlink. Check the exact parsed spelling that execution will use too.
    let canonical_executed_cwd = std::fs::canonicalize(
        requested_session_cwd
            .as_ref()
            .expect("an explicit requested cwd has its parsed form")
            .as_str(),
    )
    .map_err(|error| format!("run-workflow: --session-cwd cannot be resolved: {error}"))?;
    if !canonical_executed_cwd.starts_with(&canonical_root) {
        return Err("run-workflow: --session-cwd is outside configured allowed_cwd_root".into());
    }
    // Resolve only for admission: sandbox mounts and ACP sessions must retain the caller's
    // validated spelling, including an allowed root's symlink alias.
    Ok(requested_session_cwd)
}

fn admitted_review_checkout(
    admitted: &bridge_workflow::admission::AdmittedWorkflowRunV1,
) -> Result<PathBuf, BoxError> {
    use bridge_core::execution_policy::FrozenCheckoutEffectV1;
    let mut paths = std::collections::BTreeSet::new();
    for node in &admitted.run_spec.node_execution_identities {
        for attempt in &node.provider_attempts {
            let FrozenCheckoutEffectV1::Direct { effective_cwd, .. } = &attempt.checkout else {
                return Err(
                    "review history requires one direct checkout; worktree reviews are unsupported"
                        .into(),
                );
            };
            paths.insert(PathBuf::from(effective_cwd.as_str()).canonicalize()?);
        }
    }
    if paths.len() != 1 {
        return Err("review history refuses multiple admitted checkouts".into());
    }
    let path = paths.into_iter().next().unwrap();
    if !path.join(".git").exists() && path.ancestors().skip(1).any(|p| p.join(".git").exists()) {
        return Err(
            "review history requires a repository-root cwd; subdirectory reviews are unsupported"
                .into(),
        );
    }
    Ok(path)
}

async fn run_workflow_cmd(args: &[String]) -> Result<(), BoxError> {
    run_workflow_with_registry(args, None).await
}

#[cfg(test)]
type LocalWorkflowEvents =
    Arc<std::sync::Mutex<Vec<Result<bridge_workflow::executor::WorkflowEvent, BridgeError>>>>;

struct LocalWorkflowRegistryOverride {
    registry: Arc<dyn bridge_core::ports::AgentRegistry>,
    store: Arc<SqliteStore>,
    #[cfg(test)]
    history_reservation_error: Option<bridge_core::workflow_history::LedgerUnavailableReason>,
    #[cfg(test)]
    cancellation: Option<tokio_util::sync::CancellationToken>,
    #[cfg(test)]
    events: Option<LocalWorkflowEvents>,
}

async fn run_workflow_with_registry(
    args: &[String],
    registry_override: Option<LocalWorkflowRegistryOverride>,
) -> Result<(), BoxError> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{RUN_WORKFLOW_USAGE}");
        return Ok(());
    }
    #[cfg(test)]
    let workflow_events = registry_override.as_ref().and_then(|o| o.events.clone());
    #[cfg(test)]
    let cancellation = registry_override
        .as_ref()
        .and_then(|o| o.cancellation.clone())
        .unwrap_or_default();
    #[cfg(test)]
    let history_reservation_error = registry_override
        .as_ref()
        .and_then(|override_| override_.history_reservation_error);
    bridge_observ::init();
    let heartbeat = heartbeat::heartbeat_interval(
        args,
        std::env::var(heartbeat::HEARTBEAT_ENV).ok().as_deref(),
    )
    .map_err(|error| format!("run-workflow: {error}"))?;
    let (report_args, usage_selection) = usage::client_args(args);
    let args = &heartbeat::strip_heartbeat_flags(&report_args);
    let (
        workflow_id,
        input_path,
        out_path,
        config_path,
        session_cwd,
        serve,
        url,
        context,
        strict_brief,
        silence_cutoff,
    ) = parse_run_workflow_args(args)?;
    let identity = bridge_core::ids::AttemptIdentity::initial()?;
    println!("execution_id={}", identity.execution_id.as_str());
    println!("attempt_id={}", identity.attempt_id.as_str());
    std::io::Write::flush(&mut std::io::stdout())
        .map_err(|error| format!("run-workflow: cannot flush attempt locator: {error}"))?;
    let run_id = identity.run_id().to_string();

    let input = read_input(&input_path.to_string_lossy())
        .map_err(|e| format!("run-workflow: cannot read input {:?}: {e}", input_path))?;
    let brief_lint = bridge_core::brief_lint::lint_brief(
        &input,
        bridge_core::brief_lint::BriefLintKind::RunWorkflow,
    );
    report_brief_lint(
        "run-workflow",
        &input_path.to_string_lossy(),
        &brief_lint,
        strict_brief,
    );

    // The attempt identity also names local workflow diagnostics and artifacts.
    let run_artifact_root = session_cwd
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    write_run_workflow_brief_lint_artifact(
        None,
        Some(&run_artifact_root),
        Some(&run_id),
        &brief_lint,
        strict_brief,
    );

    enforce_strict_brief_lint("run-workflow", &brief_lint, strict_brief).inspect_err(|_| {
        write_run_workflow_brief_lint_artifact(
            out_path.as_deref(),
            None,
            None,
            &brief_lint,
            strict_brief,
        );
    })?;
    if let Err(e) = bridge_core::task_spec::validate_input(&input) {
        eprintln!("{}", e.client_message());
        return Err(e.into());
    }

    if serve {
        if !input.is_empty() {
            eprintln!(
                "run-workflow: WARNING: --serve cannot inspect the remote workflow graph; ensure workflow {workflow_id:?} has a node prompt containing {{{{input}}}} or the supplied --input may be ignored"
            );
        }
        let context = context.expect("parse_run_workflow_args requires --context with --serve");
        let result = run_workflow_serve_client(
            &workflow_id,
            &input,
            out_path.as_deref(),
            &url,
            &context,
            session_cwd.as_deref(),
            &identity,
            heartbeat,
        )
        .await;
        usage::print_selected(&usage_selection, identity.execution_id.as_str()).await;
        return result;
    }

    // Load config.
    let raw = std::fs::read_to_string(&config_path)
        .map_err(|e| format!("run-workflow: cannot read config {:?}: {e}", config_path))?;
    let cfg = config::RegistryConfig::parse(&raw)
        .map_err(|e| format!("run-workflow: config parse error: {e}"))?;

    // Local runs can warm a container_rw agent before building the registry.  Admit an explicit
    // cwd while that path is still entirely provider-free, so an outside-root request cannot
    // turn the warm-up into an agent/container effect.  Keep the original parsed cwd for the
    // workflow: canonical paths are only the containment proof, not a change to direct-mode cwd
    // semantics.
    let mut requested_session_cwd =
        validate_local_session_cwd(&session_cwd, cfg.allowed_cwd_root.as_deref())?;

    // Resolve prompt file base dir (same logic as `serve`).
    let base = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."))
        .to_path_buf();
    let wf_map = cfg
        .load_workflows(&base)
        .map_err(|e| format!("run-workflow: workflow load error: {e}"))?;

    // Resolve workflow id.
    let wf_id = bridge_core::ids::WorkflowId::parse(workflow_id.clone())
        .map_err(|e| format!("run-workflow: invalid workflow id {workflow_id:?}: {e:?}"))?;
    let graph = wf_map
        .get(&wf_id)
        .cloned()
        .ok_or_else(|| format!("run-workflow: unknown workflow {workflow_id:?}"))?;

    if let Some(error) = bridge_workflow::executor::input_consumption_error(&graph, &input) {
        eprintln!("run-workflow: ERROR: {error}");
        return Err(format!("run-workflow: {error}").into());
    }

    // Freeze exactly one history allocation before registry/session/provider effects.
    let selected_history = match cfg.store.as_ref() {
        Some(_) => {
            let path = usage::configured_store_path(&cfg, &base).expect("configured store");
            let opened = SqliteStore::open_shared_history(&path).map(Arc::new);
            #[cfg(test)]
            history_route_witness("Offline", "ConfiguredShared");
            opened
        }
        None => {
            let opened = bridge_store::sqlite::select_platform_history()
                .and_then(|selection| selection.open_concurrent())
                .map(Arc::new);
            #[cfg(test)]
            history_route_witness("Offline", "SelectedConcurrent");
            opened
        }
    };
    let selected_history = registry_override
        .as_ref()
        .map(|override_| Ok(override_.store.clone()))
        .unwrap_or(selected_history);
    if let Err(error) = &selected_history {
        if error.reason
            == bridge_core::workflow_history::LedgerUnavailableReason::UnsupportedConfiguration
        {
            return Err(format!(
                "run-workflow: history admission failed closed ({})",
                error.reason.as_str()
            )
            .into());
        }
    }
    // Accounting is mandatory for local workflows and owns the selected durable allocation,
    // independently of optional history reservation/telemetry degradation below. Never allocate
    // a second store or install accounting on the remote-client early-return path.
    let accounting_store = selected_history
        .as_ref()
        .map_err(|error| {
            format!(
                "run-workflow: accounting storage unavailable ({})",
                error.reason.as_str()
            )
        })?
        .clone();
    let usage_store = accounting_store.clone();
    let accounting = bridge_workflow::accounting::WorkflowAccountingInvocationV1::new(
        bridge_core::accounting::AccountingV1 {
            billing: Some(cfg.billing_provider_v1()?),
            budget_policy: cfg
                .governance
                .as_ref()
                .map(|caps| {
                    bridge_core::governance::BudgetPolicyV1::new(
                        caps.rules.clone(),
                        caps.allowances.clone(),
                    )
                    .map(Arc::new)
                })
                .transpose()?,
            ..bridge_core::accounting::AccountingV1::new(accounting_store.clone())
        },
        identity.clone(),
        wf_id,
    );
    let configured_harvest_store = cfg
        .store
        .as_ref()
        .and_then(|_| selected_history.as_ref().ok().cloned());
    let harvest_enabled = graph.nodes.iter().any(|node| {
        matches!(
            node.harvest_sanitization.unwrap_or_default(),
            bridge_core::attestation::HarvestSanitizationMode::AttestedPrefixV1
        )
    });
    let task_id = if harvest_enabled {
        Some(
            bridge_core::ids::TaskId::parse(run_id.clone()).map_err(|e| {
                format!("run-workflow: invalid generated task id {run_id:?}: {e:?}")
            })?,
        )
    } else {
        None
    };

    // #1d: warm the in-container LSP dep cache up front for container_rw agents. run-workflow targets ONE
    // repo (the stamped --session-cwd), so the profile + warm are resolved once and applied to every
    // container_rw entry. Best-effort: any failure degrades to no in-container nav (Part A reports it).
    let verify_cfg_raw = cfg.verify.as_ref().map(|t| t.to_config());
    // With a root, use the same caller-spelled parsed cwd that admission returns and stamps into
    // the workflow. Without a root retain the existing direct-mode spelling and behavior.
    let warm_repo: Option<std::path::PathBuf> = if cfg.allowed_cwd_root.is_some() {
        requested_session_cwd
            .as_ref()
            .map(|cwd| std::path::PathBuf::from(cwd.as_str()))
    } else {
        session_cwd.as_ref().map(std::path::PathBuf::from)
    };
    let warm_profile = match warm_repo.as_ref() {
        Some(repo) => match select_profile(&cfg, &LangArg::Auto, repo) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("[run-workflow] lsp warm: language detect skipped: {e:?}");
                None
            }
        },
        None => None,
    };

    let worktree_cfg =
        resolve_worktree_runtime_cfg(&cfg).map_err(|e| format!("run-workflow: {e}"))?;

    // Build the registry + executor using the same SpawnFn the server uses.
    let admission_cfg = RegistryConfig::parse(&raw)
        .map_err(|e| format!("run-workflow: config reparse for admission failed: {e}"))?;
    let mut snapshot = governance_config::local_workflow_snapshot(cfg)
        .map_err(|e| format!("run-workflow: registry snapshot error: {e}"))?;
    preflight_runtimes(&snapshot, None); // warn early if a sandbox runtime isn't up (verify is implement-only)
                                         // Warm ONLY container_rw agents the SELECTED workflow actually resolves (its graph nodes), not every
                                         // container_rw entry in the config: the shipped containerized.toml defines the `impl` container_rw agent
                                         // AND host-only workflows (code-review/spec-review/design) — warming config-wide would make those pay a
                                         // docker warm-fetch + registries-egress attempt for an agent they never spawn (dual-review MAJOR).
    let wf_agent_ids: std::collections::HashSet<&str> =
        graph.nodes.iter().map(|n| n.agent.as_str()).collect();
    let warms_container_rw = snapshot.entries.iter().any(|e| {
        e.kind == bridge_core::domain::AgentKind::ContainerRw
            && wf_agent_ids.contains(e.id.as_str())
    });
    if warms_container_rw {
        if let (Some(repo), Some(p)) = (warm_repo.as_ref(), warm_profile.as_ref()) {
            let verify_cfg = config::gate_verify_runtime(verify_cfg_raw, &snapshot.allowed_cmds);
            // read_only=true: the per-turn "clone" is the user's REAL repo — never mutate it.
            let warm_vol = warm_lsp_deps_step(&verify_cfg, Some(p), repo, repo, true);
            for e in &mut snapshot.entries {
                if e.kind == bridge_core::domain::AgentKind::ContainerRw
                    && wf_agent_ids.contains(e.id.as_str())
                {
                    if let Some(sb) = e.sandbox.as_mut() {
                        apply_warm_lsp(
                            &mut e.mcp,
                            &mut sb.volumes,
                            Some(p),
                            warm_vol.as_deref(),
                            repo,
                        );
                    }
                    if let Some(cmd) = e.cmd.as_mut() {
                        apply_warm_writer_env(cmd, &mut e.args, Some(p), warm_vol.as_deref());
                    }
                }
            }
        }
    }
    // Canonical config path: the owner token must match between the sweeps and the spawn factory.
    let owner_config_path =
        std::fs::canonicalize(&config_path).unwrap_or_else(|_| config_path.clone());
    // Increment A: one run identity + flock lease for the command; before-first-use crash recovery + a
    // label-scoped END-sweep (THIS run only — concurrent runs are untouched).
    let host = bridge_core::liveness::host_id();
    let instance_id = format!("{}-{}", std::process::id(), implement::nonce(8));
    let _lease = bridge_core::liveness::acquire_lease(&instance_id)
        .map_err(|e| format!("run-workflow: acquire run lease: {e}"))?;
    let run = bridge_core::run_identity::RunHandle {
        instance_id: instance_id.clone(),
        host: host.clone(),
        lease: _lease.path().to_string_lossy().to_string(),
        start: epoch_secs(),
    };
    // run-workflow never runs [verify] (implement-only) — nothing to include here.
    recover_orphans(&snapshot, &owner_config_path, &host, None);
    let _run_guard = RunEndGuard {
        runtimes: run_guard_runtimes(&snapshot, &owner_config_path, None),
        instance_id: instance_id.clone(),
    };
    if let Some(wc) = &worktree_cfg {
        bridge_worktree::sweep::sweep_orphans_async(
            wc.root.clone(),
            host.clone(),
            &bridge_core::liveness::FsLeaseProbe,
        )
        .await;
    }
    let _wt_run_guard = worktree_cfg.as_ref().and_then(|wc| {
        wc.enabled.then(|| {
            bridge_worktree::sweep::WorktreeRunEndGuard::new(
                wc.root.clone(),
                run.instance_id.clone(),
            )
        })
    });
    let policy = Arc::new(bridge_policy::permission::AutoPolicy);
    let policy_for_spawn = Arc::clone(&policy) as Arc<dyn bridge_core::ports::PolicyEngine>;
    // The node turns register on this in-process board; the heartbeat reads it directly.
    let liveness_board = Arc::new(bridge_core::turn_liveness::TurnLivenessBoard::default());
    let spawn = make_spawn_fn_with_liveness_board(
        policy_for_spawn,
        owner_config_path.clone(),
        run,
        None,
        120_000,
        worktree_cfg.clone(),
        None,
        Some(Arc::clone(&liveness_board)),
    );
    let registry: Arc<dyn AgentRegistry> = match registry_override {
        Some(override_) => override_.registry,
        None => Arc::new(
            bridge_registry::registry::Registry::new_bound_observed(snapshot, spawn)
                .map_err(|e| format!("run-workflow: registry init error: {e:?}"))?,
        ),
    };
    let executor = bridge_workflow::executor::WorkflowExecutor::new(
        Arc::clone(&registry) as Arc<dyn bridge_core::ports::AgentRegistry>
    );

    let history_kind = if admission_cfg.store.is_some() {
        bridge_core::execution_policy::HistoryAllocationKindV1::Configured
    } else {
        bridge_core::execution_policy::HistoryAllocationKindV1::Platform
    };
    let initial_ledger_admission = match &selected_history {
        Ok(_) => bridge_core::execution_policy::LedgerAdmissionV1::HistoryLedgerAdmitted {
            kind: history_kind,
        },
        Err(error) => bridge_core::execution_policy::LedgerAdmissionV1::HistoryLedgerUnavailable {
            reason: error.reason.into(),
        },
    };
    let extra_forbidden_files: Vec<PathBuf> = out_path.iter().cloned().collect();
    let workflow_admission = build_workflow_admission(
        &admission_cfg,
        Arc::clone(&registry) as Arc<dyn AgentRegistry>,
        &owner_config_path,
        worktree_cfg.as_ref(),
        std::slice::from_ref(&run_artifact_root),
        &extra_forbidden_files,
    )?;
    let mut authority = workflow_admission
        .freeze(bridge_workflow::admission::WorkflowAdmissionRequestV1 {
            attempt_id: identity.attempt_id.clone(),
            graph: graph.clone(),
            requested_session_cwd: requested_session_cwd.clone(),
            policy_invocation: bridge_core::execution_policy::ExecutionPolicyInvocationV1 {
                silence_cutoff,
                ..bridge_core::execution_policy::ExecutionPolicyInvocationV1::default()
            },
            ledger_admission: initial_ledger_admission,
            // R2f1b: production admission mints no V3 contract (slice-2 brief §5.2).
            r2f1b: None,
        })
        .await
        .map_err(|error| format!("run-workflow: frozen admission failed: {error:?}"))?;

    let review_enabled = admission_cfg.custody.review_history
        && admission_cfg
            .workflows
            .iter()
            .any(|workflow| workflow.id == workflow_id && workflow.review);
    let review_clone = if review_enabled {
        admitted_review_checkout(&authority)?
    } else {
        run_artifact_root.clone()
    };
    if review_enabled && review_clone.join(".git").is_file() {
        return Err("review history requires a standalone repository checkout".into());
    }
    let _review_lock = if review_enabled && review_clone.join(".git").is_dir() {
        Some(implement_resume::acquire_operation_lock(&review_clone)?)
    } else {
        None
    };
    let review_publication = if _review_lock.is_some() {
        let mut ck = implement_resume::workflow_review_checkpoint(&review_clone)?
            .ok_or("review checkpoint unavailable")?;
        let sha = bridge_controller::evidence::review_head(&review_clone)?;
        ck.current_commit = Some(sha.clone());
        let invocation = bridge_controller::evidence::begin_revision_review(
            &review_clone,
            &ck,
            &admission_cfg.custody,
            &admission_cfg.evidence,
            &workflow_id,
            1,
            &sha,
        )?;
        let snapshot = bridge_controller::evidence::ReviewSnapshot::new(&review_clone, &sha)?;
        requested_session_cwd = Some(snapshot.cwd()?);
        // Freeze again so execution, delivery fingerprints and persisted authority all name the snapshot.
        authority = workflow_admission
            .freeze(bridge_workflow::admission::WorkflowAdmissionRequestV1 {
                attempt_id: identity.attempt_id.clone(),
                graph: graph.clone(),
                requested_session_cwd: requested_session_cwd.clone(),
                policy_invocation: bridge_core::execution_policy::ExecutionPolicyInvocationV1 {
                    silence_cutoff,
                    ..Default::default()
                },
                ledger_admission: authority.run_spec.ledger_admission.clone(),
                r2f1b: None,
            })
            .await?;
        if admitted_review_checkout(&authority)? != snapshot.path.canonicalize()? {
            return Err("review snapshot differs from admitted checkout".into());
        }
        Some((ck, invocation, snapshot))
    } else {
        None
    };

    let operator_chains = admission_cfg.fallback_chains_v1()?;
    if admission_cfg.governance.is_none() && !operator_chains.is_empty() {
        authority = workflow_admission.bind_local_chains(authority, &operator_chains)?;
    }
    let candidate_task = authority
        .run_spec
        .fallback_chains
        .as_ref()
        .map(|_| bridge_core::ids::TaskId::parse(identity.execution_id.as_str()))
        .transpose()?;
    if let Some(task) = candidate_task.clone() {
        use bridge_core::task_store::{
            TaskAttemptLocator, TaskRecord, TaskRecordStatus, TaskStore,
        };
        let now = bridge_core::task_store::system_wall_now_ms();
        accounting_store
            .create_with_attempt_locator(
                &TaskRecord {
                    id: task.clone(),
                    workflow: workflow_id.clone(),
                    status: TaskRecordStatus::Working,
                    result: None,
                    error: None,
                    created_ms: now,
                    updated_ms: now,
                    last_artifact_ms: None,
                    input: input.clone(),
                    workflow_spec_json: Some(String::from_utf8(
                        authority.run_spec.encode_snapshot_v2()?,
                    )?),
                    resume_attempts: 0,
                    session_cwd: authority
                        .run_spec
                        .requested_session_cwd
                        .as_ref()
                        .map(|cwd| cwd.as_str().into()),
                    batch_id: None,
                    item_id: None,
                    artifacts_purged_at: None,
                },
                &TaskAttemptLocator {
                    identity: identity.clone(),
                    telemetry_unavailable: None,
                },
            )
            .await?;
    }

    // Optional history remains fail-open except for identity collision and an
    // unsupported physical-accounting configuration. Both fail closed before
    // any session/provider effect.
    let offline_telemetry = bridge_coordinator::detached::AttemptTelemetryState::default();
    if admission_cfg.governance.is_some() {
        local_workflow_accounting::establish_coverage(accounting_store.as_ref()).await?;
    }
    let history_store = match selected_history {
        Ok(store) => {
            let reservation = bridge_core::workflow_history::AttemptReservation {
                identity: identity.clone(),
                task_id: candidate_task.clone(),
                workflow: workflow_id.clone(),
                task_class: "workflow".into(),
                surface: bridge_core::workflow_history::ExecutionSurface::Offline,
                policy: "r2f1a".into(),
                workload_fingerprint: authority.run_spec.workload_fingerprint.clone(),
                started_ms: bridge_core::task_store::system_wall_now_ms(),
                workload_fingerprint_complete: true,
                prompt_acceptance: "not_dispatched".into(),
                pinned: false,
            };
            let mut nodes = authority
                .run_spec
                .graph
                .nodes
                .iter()
                .map(|node| node.id.clone())
                .collect::<Vec<_>>();
            nodes.sort();
            let expected_node_count = u32::try_from(nodes.len())
                .map_err(|_| "run-workflow: structured node roster exceeds u32")?;
            let nodes = nodes
                .into_iter()
                .enumerate()
                .map(|(ordinal, node)| {
                    Ok(bridge_core::workflow_history::HistoryNodeReservationV1 {
                        node,
                        sorted_ordinal: u32::try_from(ordinal)
                            .map_err(|_| "run-workflow: structured node ordinal exceeds u32")?,
                    })
                })
                .collect::<Result<Vec<_>, &str>>()?;
            let controls_json = String::from_utf8(
                authority
                    .run_spec
                    .controls
                    .encode_canonical()
                    .map_err(|error| format!("run-workflow: controls encoding failed: {error}"))?,
            )
            .map_err(|_| "run-workflow: controls encoding was not UTF-8")?;
            let structured_reservation = bridge_core::workflow_history::AttemptReservationV2 {
                schema_version: bridge_core::workflow_history::WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V1,
                reservation,
                controls_json,
                controls_fingerprint: authority.run_spec.controls_fingerprint.clone(),
                expected_node_count,
                nodes,
            };
            let reservation_result = {
                let reservation = bridge_core::workflow_history::WorkflowHistoryStore::reserve_v2(
                    store.as_ref(),
                    &structured_reservation,
                );
                #[cfg(not(test))]
                let reservation_result = reservation.await;
                #[cfg(test)]
                let reservation_result = match history_reservation_error {
                    Some(reason) => Err(bridge_core::workflow_history::LedgerError::new(reason)),
                    None => reservation.await,
                };
                reservation_result
            };
            match reservation_result {
                Ok(()) => Some(store),
                Err(error)
                    if matches!(
                        error.reason,
                        bridge_core::workflow_history::LedgerUnavailableReason::Collision
                            | bridge_core::workflow_history::LedgerUnavailableReason::UnsupportedConfiguration
                    ) =>
                {
                    return Err(format!(
                        "run-workflow: history admission failed closed ({})",
                        error.reason.as_str()
                    )
                    .into());
                }
                Err(error) => {
                    offline_telemetry.record(error.reason);
                    eprintln!("telemetry_unavailable{{reason={}}}", error.reason.as_str());
                    let mut run_spec = (*authority.run_spec).clone();
                    run_spec.ledger_admission =
                        bridge_core::execution_policy::LedgerAdmissionV1::HistoryLedgerUnavailable {
                            reason: error.reason.into(),
                        };
                    run_spec.validate().map_err(|invalid| {
                        format!("run-workflow: degraded frozen admission invalid: {invalid}")
                    })?;
                    authority.run_spec = Arc::new(run_spec);
                    None
                }
            }
        }
        Err(error) => {
            offline_telemetry.record(error.reason);
            eprintln!("telemetry_unavailable{{reason={}}}", error.reason.as_str());
            None
        }
    };

    // History admission may replace the frozen run spec with its degraded
    // ledger state. Install fallback only after that state is final so the
    // executor and diagnostic context share the exact same authority.
    let executor = if let Some(task) = candidate_task.clone() {
        executor.with_local_fallback(
            workflow_admission,
            authority.clone(),
            accounting_store.clone(),
            task,
        )
    } else {
        executor
    };

    let (harvest_audit_store, harvest_audit_path) = run_workflow_harvest_audit_store(
        &admission_cfg,
        configured_harvest_store,
        &base,
        &run_artifact_root,
        &run_id,
        harvest_enabled,
    )?;
    if let Some(path) = harvest_audit_path.as_ref() {
        eprintln!(
            "[run-workflow] harvest audit store {} task_id {}",
            path.display(),
            run_id
        );
    }

    // Per-request session cwd: thread it into the context so EVERY node's agent works in the target
    // dir (a container_rw :rw target, or the repo a reader reads) — not the launch cwd.
    let mut ctx = match requested_session_cwd {
        Some(cwd) => bridge_workflow::executor::WorkflowRunContext {
            session_cwd: Some(cwd),
            make_rich_sink: None,
            ..bridge_workflow::executor::WorkflowRunContext::default()
        },
        None => bridge_workflow::executor::WorkflowRunContext::default(),
    };
    ctx.task_id = task_id;
    ctx.harvest_audit_store = harvest_audit_store;
    let observer_key = local_workflow_observer_key(&identity);
    ctx.observer_key = Some(observer_key.clone());
    let attempt_timing = RunWorkflowAttemptTiming::new(identity.attempt_id.as_str().to_string());
    let activity_recorder = attempt_timing.telemetry.recorder();
    let terminal_evidence = attempt_timing.telemetry.evidence();
    ctx.make_rich_sink = Some(attempt_timing.rich_sink_factory());
    let _ = activity_recorder.record(
        bridge_core::attempt_activity::AttemptPhase::Configure,
        bridge_core::attempt_activity::ActivityReason::PhaseTransition,
        1,
    );

    let diagnostic_ctx = bridge_workflow::executor::WorkflowDiagnosticContext::in_memory(ctx);
    let diagnostic_ctx = match history_store.as_ref() {
        Some(store) => {
            let barrier = local_workflow_accounting::dispatch_barrier(
                store.clone(),
                identity.attempt_id.clone(),
                offline_telemetry.clone(),
            );
            diagnostic_ctx.with_prompt_dispatch_barrier(barrier)
        }
        None => diagnostic_ctx,
    };
    let diagnostic_ctx = match history_store.as_ref() {
        Some(store) => {
            let trigger_store = store.clone();
            let attempt_id = identity.attempt_id.clone();
            let trigger_telemetry = offline_telemetry.clone();
            let barrier: bridge_workflow::executor::PolicyTriggerBarrier = Arc::new(
                move |checkpoint: bridge_workflow::executor::PolicyTriggerCheckpointV1| {
                    let trigger_store = trigger_store.clone();
                    let attempt_id = attempt_id.clone();
                    let trigger_telemetry = trigger_telemetry.clone();
                    Box::pin(async move {
                        match bridge_core::workflow_history::WorkflowHistoryStore::commit_node_terminal_v2(
                            trigger_store.as_ref(),
                            &attempt_id,
                            &checkpoint.node,
                            &checkpoint.terminal_json,
                            Some(&checkpoint.policy_trigger_json),
                        )
                        .await
                        {
                            Ok(
                                bridge_core::workflow_history::TerminalWrite::Applied
                                | bridge_core::workflow_history::TerminalWrite::Replayed,
                            ) => bridge_workflow::fanout::PolicyTriggerBarrierResultV1::OfflineHistoryCommitted,
                            Ok(bridge_core::workflow_history::TerminalWrite::Conflict) => {
                                bridge_workflow::fanout::PolicyTriggerBarrierResultV1::PrimaryFailed
                            }
                            Err(error)
                                if matches!(
                                    error.reason,
                                    bridge_core::workflow_history::LedgerUnavailableReason::Collision
                                        | bridge_core::workflow_history::LedgerUnavailableReason::UnsupportedConfiguration
                                ) =>
                            {
                                bridge_workflow::fanout::PolicyTriggerBarrierResultV1::PrimaryFailed
                            }
                            Err(error) => {
                                trigger_telemetry.record(error.reason);
                                eprintln!(
                                    "telemetry_unavailable{{reason={}}}",
                                    error.reason.as_str()
                                );
                                bridge_workflow::fanout::PolicyTriggerBarrierResultV1::OfflineTelemetryUnavailable {
                                    reason: error.reason,
                                }
                            }
                        }
                    }) as std::pin::Pin<
                        Box<
                            dyn std::future::Future<
                                    Output = bridge_workflow::fanout::PolicyTriggerBarrierResultV1,
                                > + Send,
                        >,
                    >
                },
            );
            diagnostic_ctx.with_policy_trigger_barrier(barrier)
        }
        None => diagnostic_ctx,
    };
    let diagnostic_ctx = diagnostic_ctx
        .with_accounting(accounting)
        .with_admitted_workflow_run(authority)
        .map_err(|error| format!("run-workflow: frozen authority refused: {error:?}"))?;

    // Run the workflow.
    use bridge_workflow::executor::{WorkflowEvent, WorkflowOutcome};
    use futures::StreamExt;
    let expected_node_count = graph.nodes.len();
    #[cfg(not(test))]
    let cancellation = tokio_util::sync::CancellationToken::new();
    let mut stream =
        executor.run_with_diagnostic_context(graph, input, run_id, cancellation, diagnostic_ctx);
    let beat = heartbeat::spawn_heartbeat(
        heartbeat,
        heartbeat::board_poller(liveness_board, observer_key),
        None,
    );
    let mut output = String::new();
    let mut ok = true;
    let mut terminal_outcome = "failed";
    let mut completed_nodes = 0_u32;
    let mut failed_nodes = 0_u32;
    let mut cleanup_disposition = "unknown";
    let mut cleanup_ms = 0_u64;
    let mut terminal_seen = false;
    let mut structured_terminals = std::collections::BTreeMap::new();
    let mut structured_evidence_invalid = false;
    let mut completed_output = std::collections::BTreeMap::new();
    let mut budget_refusal = None;
    let mut policy_trigger_json: Option<String> = None;
    while let Some(item) = stream.next().await {
        #[cfg(test)]
        if let Some(events) = workflow_events.as_ref() {
            events.lock().unwrap().push(item.clone());
        }
        match item {
            Ok(WorkflowEvent::NodeStarted { node, selection }) => {
                let ordinal = u64::from(completed_nodes)
                    .saturating_add(u64::from(failed_nodes))
                    .saturating_add(1);
                let _ = activity_recorder.record(
                    bridge_core::attempt_activity::AttemptPhase::Provider,
                    bridge_core::attempt_activity::ActivityReason::PhaseTransition,
                    ordinal,
                );
                eprintln!(
                    "[workflow] node {} started; configured selection: {:?}",
                    node.as_str(),
                    selection
                );
            }
            Ok(WorkflowEvent::NodeFinished {
                node,
                ok: node_ok,
                usage: _,
                terminal_json,
                policy_trigger_json: node_policy_trigger_json,
                policy_trigger_barrier_result: _,
                output: node_output,
            }) => {
                if node_ok {
                    completed_output.insert(node.as_str().to_owned(), node_output);
                    completed_nodes = completed_nodes.saturating_add(1);
                } else {
                    failed_nodes = failed_nodes.saturating_add(1);
                }
                let completed_set =
                    u64::from(completed_nodes).saturating_add(u64::from(failed_nodes));
                let _ = activity_recorder.record(
                    bridge_core::attempt_activity::AttemptPhase::Waiter,
                    bridge_core::attempt_activity::ActivityReason::CompletedSetGrowth,
                    completed_set,
                );
                eprintln!(
                    "[workflow] node {} {}",
                    node.as_str(),
                    if node_ok { "ok" } else { "failed" }
                );
                usage::print_local_node(
                    usage_store.as_ref(),
                    identity.execution_id.as_str(),
                    node.as_str(),
                )
                .await;
                if let (Some(store), Some(terminal_json)) =
                    (history_store.as_ref(), terminal_json.as_deref())
                {
                    let persisted =
                        bridge_core::workflow_history::WorkflowHistoryStore::commit_node_terminal_v2(
                            store.as_ref(),
                            &identity.attempt_id,
                            &node,
                            terminal_json,
                            node_policy_trigger_json.as_deref(),
                        )
                        .await;
                    match persisted {
                        Ok(
                            bridge_core::workflow_history::TerminalWrite::Applied
                            | bridge_core::workflow_history::TerminalWrite::Replayed,
                        ) => {}
                        Ok(bridge_core::workflow_history::TerminalWrite::Conflict) => {
                            offline_telemetry.record(
                                bridge_core::workflow_history::LedgerUnavailableReason::Collision,
                            );
                            eprintln!("telemetry_unavailable{{reason=collision}}");
                            structured_evidence_invalid = true;
                        }
                        Err(error) => {
                            offline_telemetry.record(error.reason);
                            eprintln!("telemetry_unavailable{{reason={}}}", error.reason.as_str());
                            structured_evidence_invalid = true;
                        }
                    }
                }
                if let Some(terminal_json) = terminal_json {
                    let node_json = serde_json::to_string(node.as_str())
                        .unwrap_or_else(|_| "\"invalid-node\"".into());
                    eprintln!("node_terminal{{node={node_json},terminal_json={terminal_json}}}");
                    match bridge_core::execution_policy::NodeTerminalV1::decode_canonical(
                        terminal_json.as_bytes(),
                    ) {
                        Ok(terminal) => {
                            if structured_terminals
                                .insert(node.as_str().to_owned(), terminal)
                                .is_some()
                            {
                                structured_evidence_invalid = true;
                            }
                        }
                        Err(_) => structured_evidence_invalid = true,
                    }
                }
                if let Some(trigger_json) = node_policy_trigger_json {
                    eprintln!("policy_trigger{{json={trigger_json}}}");
                    if bridge_core::execution_policy::PolicyTriggerV1::decode_canonical(
                        trigger_json.as_bytes(),
                    )
                    .is_err()
                        || policy_trigger_json
                            .as_ref()
                            .is_some_and(|prior| prior != &trigger_json)
                    {
                        structured_evidence_invalid = true;
                    } else {
                        policy_trigger_json = Some(trigger_json);
                    }
                }
            }
            Ok(WorkflowEvent::CleanupObserved {
                disposition,
                duration_ms,
            }) => {
                let _ = activity_recorder.record(
                    bridge_core::attempt_activity::AttemptPhase::Cleanup,
                    bridge_core::attempt_activity::ActivityReason::PhaseTransition,
                    1,
                );
                cleanup_disposition = disposition.as_str();
                cleanup_ms = duration_ms;
            }
            Ok(WorkflowEvent::Terminal { outcome, output: o }) => {
                terminal_seen = true;
                output = o;
                ok = matches!(
                    outcome,
                    WorkflowOutcome::Completed | WorkflowOutcome::CompletedDegraded
                );
                terminal_outcome = match outcome {
                    WorkflowOutcome::Completed => "completed",
                    WorkflowOutcome::CompletedDegraded => "completed_degraded",
                    WorkflowOutcome::Failed => "failed",
                    WorkflowOutcome::Canceled => "canceled",
                };
            }
            Err(e) => {
                if matches!(e, BridgeError::BudgetRefused { .. }) {
                    eprintln!("[workflow] error: {}", e.client_message());
                    budget_refusal = Some(e);
                } else {
                    eprintln!("[workflow] error: {e:?}");
                }
                ok = false;
            }
        }
    }
    drop(beat);
    let prefinal_ms = attempt_timing.elapsed_ms();
    let cleanup_ms = cleanup_ms.min(prefinal_ms);
    let work_ms = prefinal_ms.saturating_sub(cleanup_ms);
    let finalization_started_ms = attempt_timing.elapsed_ms();
    let structured_node_counts = if !structured_evidence_invalid
        && structured_terminals.len() == expected_node_count
    {
        bridge_coordinator::detached::structured_node_counts_v1(structured_terminals.values()).ok()
    } else {
        None
    };
    let structured_evidence_complete = structured_node_counts.is_some();
    if terminal_seen && !structured_evidence_complete {
        eprintln!("[workflow] error: incomplete structured node evidence");
        ok = false;
        terminal_outcome = "failed";
    }

    // Resolve negotiated terminal evidence before publishing either the output
    // or the process result. Unsupported legacy turns retain their stream
    // outcome. This run-level decision does not revise completed node records;
    // it is recorded in the candidate task and attempt summary below.
    let evidence_counts = terminal_evidence.counts();
    let single_evidence = terminal_evidence.single_turn();
    let (
        evidence_capability,
        evidence_version,
        evidence_source,
        evidence_complete,
        producer_terminal,
        final_message,
        process_liveness,
        resolved_reason,
    ) = match single_evidence {
        Some((
            capability,
            completeness,
            producer,
            final_presence,
            drained,
            child_liveness,
            deliverable_final_present,
        )) => {
            let mut resolved_reason = None;
            if capability == bridge_core::terminal_evidence::EvidenceCapability::V1 {
                let resolved = bridge_core::terminal_evidence::resolve_terminal(
                    bridge_core::terminal_evidence::TerminalObservation {
                        capability,
                        completeness,
                        producer,
                        final_presence,
                        prompt_rpc: if matches!(
                            terminal_outcome,
                            "completed" | "completed_degraded"
                        ) {
                            bridge_core::terminal_evidence::PromptRpcObservation::Resolved
                        } else {
                            bridge_core::terminal_evidence::PromptRpcObservation::RejectedAcceptedOrUncertain
                        },
                        ordered_notifications_drained: drained,
                        deliverable_final_present,
                        child_liveness,
                    },
                );
                if terminal_outcome != "completed_degraded" {
                    terminal_outcome = resolved.outcome.as_str();
                }
                resolved_reason = Some(resolved.reason.as_str());
            }
            (
                match capability {
                    bridge_core::terminal_evidence::EvidenceCapability::Unsupported => {
                        "unsupported"
                    }
                    bridge_core::terminal_evidence::EvidenceCapability::MalformedAdvertisement
                    | bridge_core::terminal_evidence::EvidenceCapability::V1 => "v1",
                },
                match capability {
                    bridge_core::terminal_evidence::EvidenceCapability::Unsupported => "none",
                    bridge_core::terminal_evidence::EvidenceCapability::MalformedAdvertisement
                    | bridge_core::terminal_evidence::EvidenceCapability::V1 => "v1",
                },
                if completeness == bridge_core::terminal_evidence::EvidenceCompleteness::Complete {
                    "adapter"
                } else {
                    "none"
                },
                completeness == bridge_core::terminal_evidence::EvidenceCompleteness::Complete,
                match producer {
                    bridge_core::terminal_evidence::ProducerTerminal::Unknown => "unknown",
                    bridge_core::terminal_evidence::ProducerTerminal::Completed => "completed",
                    bridge_core::terminal_evidence::ProducerTerminal::Interrupted => "interrupted",
                    bridge_core::terminal_evidence::ProducerTerminal::Failed => "failed",
                },
                match final_presence {
                    bridge_core::terminal_evidence::FinalPresence::Unknown => "unknown",
                    bridge_core::terminal_evidence::FinalPresence::Nonempty => "nonempty",
                    bridge_core::terminal_evidence::FinalPresence::Absent => "absent",
                },
                match child_liveness {
                    bridge_core::terminal_evidence::AcpChildLiveness::Unknown => "unknown",
                    bridge_core::terminal_evidence::AcpChildLiveness::Live => "live",
                    bridge_core::terminal_evidence::AcpChildLiveness::Exited => "exited",
                },
                resolved_reason,
            )
        }
        None => (
            if evidence_counts.reached == 0 {
                "not_applicable"
            } else {
                "unknown"
            },
            "none",
            "none",
            evidence_counts.reached == 0,
            "unknown",
            "unknown",
            "unknown",
            None,
        ),
    };
    if !matches!(terminal_outcome, "completed" | "completed_degraded") {
        ok = false;
    }
    if terminal_seen && !structured_evidence_complete {
        terminal_outcome = "failed";
        ok = false;
    }

    if let Some((ck, invocation, snapshot)) = review_publication {
        let snapshot_valid = snapshot
            .validate(ck.current_commit.as_deref().unwrap())
            .is_ok();
        bridge_controller::evidence::finish_revision_review(
            &review_clone,
            &ck,
            &admission_cfg.evidence,
            invocation,
            ok && terminal_seen && snapshot_valid,
            &output,
        )?;
        if !snapshot_valid {
            return Err("review snapshot changed; labels remain incomplete".into());
        }
    }
    write_run_workflow_brief_lint_artifact(
        out_path.as_deref(),
        None,
        None,
        &brief_lint,
        strict_brief,
    );

    // Preserve completed bytes before publishing the failed terminal result.
    let preservation_error = if budget_refusal.is_some() {
        match governance_output::preserve(&completed_output) {
            Ok(path) => {
                eprintln!("[workflow] completed output retained at {}", path.display());
                None
            }
            Err(error) => Some(format!(
                "run-workflow: cannot preserve completed output: {error}"
            )),
        }
    } else {
        None
    };
    // Write output.
    let output_error = if let Some(out) = out_path {
        std::fs::write(&out, &output)
            .err()
            .map(|error| format!("run-workflow: cannot write output {:?}: {error}", out))
    } else {
        print!("{output}");
        None
    };
    let output_error = output_error.or(preservation_error);
    if output_error.is_some() {
        ok = false;
        terminal_outcome = "failed";
    }
    let finalization_ms = attempt_timing
        .elapsed_ms()
        .saturating_sub(finalization_started_ms);

    if let Some(task) = candidate_task {
        use bridge_core::task_store::{TaskRecordStatus, TaskStore};
        usage_store
            .set_terminal(
                &task,
                if terminal_outcome == "canceled" {
                    TaskRecordStatus::Canceled
                } else if ok {
                    TaskRecordStatus::Completed
                } else {
                    TaskRecordStatus::Failed
                },
                Some(&output),
                None,
                bridge_core::task_store::system_wall_now_ms(),
            )
            .await?;
    }

    // The resolved result/output is published before summary finalization; a
    // summary-store failure cannot roll back bytes already handed to the caller.
    if let Some(store) = history_store {
        let end_to_end_ms = attempt_timing.elapsed_ms();
        let _ = activity_recorder.record(
            bridge_core::attempt_activity::AttemptPhase::TerminalStore,
            bridge_core::attempt_activity::ActivityReason::PhaseTransition,
            1,
        );
        let telemetry_complete = terminal_seen
            && structured_evidence_complete
            && offline_telemetry.reason().is_none()
            && !evidence_counts.overflowed
            && activity_recorder
                .tally()
                .is_some_and(|tally| !tally.overflowed);
        let terminal_reason = if output_error.is_some() {
            "output_write_failed"
        } else if !structured_evidence_complete {
            "structured_node_evidence_invalid"
        } else {
            resolved_reason.unwrap_or(terminal_outcome)
        };
        let terminal = bridge_core::workflow_history::AttemptTerminal {
            completed_ms: bridge_core::task_store::system_wall_now_ms(),
            work_ms,
            end_to_end_ms,
            queue_ms: 0,
            cancellation_ms: 0,
            cleanup_ms,
            finalization_ms,
            outcome: terminal_outcome.into(),
            terminal_reason: terminal_reason.into(),
            producer_terminal: producer_terminal.into(),
            final_message: final_message.into(),
            process_liveness: process_liveness.into(),
            terminal_evidence_capability: evidence_capability.into(),
            terminal_evidence_version: evidence_version.into(),
            terminal_evidence_source: evidence_source.into(),
            terminal_evidence_complete: evidence_complete,
            terminal_evidence_counts: evidence_counts,
            degraded: terminal_outcome != "completed" || !telemetry_complete,
            prompt_acceptance: "unknown".into(),
            cleanup_disposition: cleanup_disposition.into(),
            node_counts: structured_node_counts.unwrap_or(
                bridge_core::workflow_history::NodeCounts {
                    completed: completed_nodes,
                    failed: failed_nodes,
                    ..bridge_core::workflow_history::NodeCounts::default()
                },
            ),
            policy_trigger_json: policy_trigger_json.clone(),
            phase_durations: vec![
                bridge_core::workflow_history::PhaseDuration {
                    phase: "work".into(),
                    duration_ms: work_ms,
                },
                bridge_core::workflow_history::PhaseDuration {
                    phase: "cleanup".into(),
                    duration_ms: cleanup_ms,
                },
                bridge_core::workflow_history::PhaseDuration {
                    phase: "finalization".into(),
                    duration_ms: finalization_ms,
                },
            ],
            telemetry_complete,
            monotonic_clock: true,
        };
        let unavailable = match bridge_core::workflow_history::WorkflowHistoryStore::terminalize(
            store.as_ref(),
            &identity.attempt_id,
            &terminal,
        )
        .await
        {
            Ok(bridge_core::workflow_history::TerminalWrite::Applied)
            | Ok(bridge_core::workflow_history::TerminalWrite::Replayed) => None,
            Ok(bridge_core::workflow_history::TerminalWrite::Conflict) => {
                Some(bridge_core::workflow_history::LedgerUnavailableReason::Collision)
            }
            Err(error) => Some(error.reason),
        };
        if unavailable.is_none() {
            if let Some(tally) = activity_recorder.tally() {
                if let Err(error) =
                    bridge_core::workflow_history::WorkflowHistoryStore::record_activity_tally(
                        store.as_ref(),
                        &identity.attempt_id,
                        &tally,
                    )
                    .await
                {
                    eprintln!("telemetry_unavailable{{reason={}}}", error.reason.as_str());
                }
            }
        }
        if let Some(reason) = unavailable {
            eprintln!("telemetry_unavailable{{reason={}}}", reason.as_str());
        }
    }

    // R5: the output-write failure is a HANDLED terminal and must settle like any other; it
    // previously returned early, past the epilogue, and fell to `Drop`.
    settle_worktree_run_end(
        _wt_run_guard.as_ref(),
        match (output_error, ok) {
            (Some(error), _) => Err(error.into()),
            (None, true) => Ok(()),
            (None, false) => Err(budget_refusal.map_or_else(
                || BoxError::from("run-workflow: workflow did not complete successfully"),
                |error| BoxError::from(error.client_message()),
            )),
        },
    )
}

const WORKFLOW_STATS_USAGE: &str = "\
usage: a2a-bridge workflow-stats [--config <path> | --store <path>]
                                 [--start-ms <epoch-ms>] [--end-ms <epoch-ms>] [--json]
       a2a-bridge workflow-stats get <attempt-id>
                                 [--config <path> | --store <path>] [--json]
       a2a-bridge workflow-stats pin <attempt-id>
                                 [--config <path> | --store <path>] [--json]
       a2a-bridge workflow-stats unpin <attempt-id>
                                 [--config <path> | --store <path>] [--json]

Read one active or terminal attempt, completed summaries, or explicitly protect/unprotect one incident row.
An explicit --store path must be absolute; relative [store] paths selected through --config remain
relative to that config's canonical parent directory.";

#[derive(Debug)]
enum WorkflowStatsCliError {
    AttemptIdRequired,
    InvalidAttemptId,
    IncompatibleFlags,
    AttemptNotFound,
    StorePathNotAbsolute,
}

impl std::fmt::Display for WorkflowStatsCliError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let code = match self {
            Self::AttemptIdRequired => "attempt_id_required",
            Self::InvalidAttemptId => "invalid_attempt_id",
            Self::IncompatibleFlags => "incompatible_flags",
            Self::AttemptNotFound => "attempt_not_found",
            Self::StorePathNotAbsolute => "store_path_not_absolute",
        };
        write!(formatter, "workflow-stats: {code}")
    }
}

impl std::error::Error for WorkflowStatsCliError {}

enum WorkflowStatsAction {
    Report,
    Get {
        attempt_id: bridge_core::ids::AttemptId,
    },
    SetPinned {
        attempt_id: bridge_core::ids::AttemptId,
        pinned: bool,
    },
}

struct WorkflowStatsArgs {
    action: WorkflowStatsAction,
    config: Option<String>,
    store: Option<String>,
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    json: bool,
}

fn parse_workflow_stats_args(args: &[String]) -> Result<WorkflowStatsArgs, BoxError> {
    let mut index = 0;
    let action = match args.first().map(String::as_str) {
        Some(action @ ("get" | "pin" | "unpin")) => {
            let raw = args
                .get(1)
                .filter(|value| !value.starts_with('-'))
                .ok_or(WorkflowStatsCliError::AttemptIdRequired)?;
            let attempt_id = bridge_core::ids::AttemptId::parse(raw.clone())
                .map_err(|_| WorkflowStatsCliError::InvalidAttemptId)?;
            index = 2;
            if action == "get" {
                WorkflowStatsAction::Get { attempt_id }
            } else {
                WorkflowStatsAction::SetPinned {
                    attempt_id,
                    pinned: action == "pin",
                }
            }
        }
        _ => WorkflowStatsAction::Report,
    };

    let mut parsed = WorkflowStatsArgs {
        action,
        config: None,
        store: None,
        start_ms: None,
        end_ms: None,
        json: false,
    };
    while index < args.len() {
        let option = args[index].as_str();
        if matches!(option, "--start-ms" | "--end-ms")
            && !matches!(&parsed.action, WorkflowStatsAction::Report)
        {
            return Err(WorkflowStatsCliError::IncompatibleFlags.into());
        }
        match option {
            "--config" | "--store" | "--start-ms" | "--end-ms" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| format!("workflow-stats: {option} requires a value"))?
                    .clone();
                index += 2;
                match option {
                    "--config" if parsed.config.is_none() => parsed.config = Some(value),
                    "--store" if parsed.store.is_none() => parsed.store = Some(value),
                    "--start-ms" if parsed.start_ms.is_none() => {
                        parsed.start_ms = Some(
                            value
                                .parse()
                                .map_err(|_| "workflow-stats: --start-ms must be an integer")?,
                        );
                    }
                    "--end-ms" if parsed.end_ms.is_none() => {
                        parsed.end_ms = Some(
                            value
                                .parse()
                                .map_err(|_| "workflow-stats: --end-ms must be an integer")?,
                        );
                    }
                    _ => return Err(format!("workflow-stats: duplicate {option}").into()),
                }
            }
            "--json" if !parsed.json => {
                parsed.json = true;
                index += 1;
            }
            "--json" => return Err("workflow-stats: duplicate --json".into()),
            other => {
                return Err(format!(
                    "workflow-stats: unknown argument {other:?}\n{WORKFLOW_STATS_USAGE}"
                )
                .into());
            }
        }
    }
    if parsed.config.is_some() && parsed.store.is_some() {
        return Err(WorkflowStatsCliError::IncompatibleFlags.into());
    }
    if parsed
        .store
        .as_deref()
        .is_some_and(|path| !std::path::Path::new(path).is_absolute())
    {
        return Err(WorkflowStatsCliError::StorePathNotAbsolute.into());
    }
    Ok(parsed)
}

fn workflow_stats_path(
    args: &WorkflowStatsArgs,
) -> Result<
    (
        std::path::PathBuf,
        Option<bridge_store::sqlite::HistoryAllocationKind>,
    ),
    BoxError,
> {
    if let Some(path) = &args.store {
        return Ok((std::path::PathBuf::from(path), None));
    }
    if let Some(config_path) = &args.config {
        // Match the live owner exactly: MCP canonicalizes its config before
        // resolving a relative store path. Resolving relative to a symlink's
        // spelling here could otherwise select an unrelated ledger.
        let config_path = std::fs::canonicalize(config_path)
            .map_err(|error| format!("workflow-stats: cannot resolve config path: {error}"))?;
        let raw = std::fs::read_to_string(&config_path)?;
        let cfg = config::RegistryConfig::parse(&raw)?;
        return match cfg.store {
            Some(store) => {
                let path = std::path::PathBuf::from(store.path);
                Ok((
                    if path.is_absolute() {
                        path
                    } else {
                        config_path
                            .parent()
                            .unwrap_or_else(|| std::path::Path::new("."))
                            .join(path)
                    },
                    Some(bridge_store::sqlite::HistoryAllocationKind::Configured),
                ))
            }
            None => bridge_store::sqlite::platform_history_path()
                .map(|path| {
                    (
                        path,
                        Some(bridge_store::sqlite::HistoryAllocationKind::Platform),
                    )
                })
                .map_err(|error| format!("workflow-stats: {error}").into()),
        };
    }
    bridge_store::sqlite::platform_history_path()
        .map(|path| {
            (
                path,
                Some(bridge_store::sqlite::HistoryAllocationKind::Platform),
            )
        })
        .map_err(|error| format!("workflow-stats: {error}").into())
}

async fn workflow_stats_cmd(args: &[String]) -> Result<(), BoxError> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{WORKFLOW_STATS_USAGE}");
        return Ok(());
    }
    let parsed = parse_workflow_stats_args(args)?;
    let (path, allocation_kind) = workflow_stats_path(&parsed)?;

    match parsed.action {
        WorkflowStatsAction::Get { attempt_id } => {
            let store = match allocation_kind {
                Some(bridge_store::sqlite::HistoryAllocationKind::Configured) => {
                    SqliteStore::open_configured_history_read_only(&path)
                }
                Some(bridge_store::sqlite::HistoryAllocationKind::Platform) => {
                    SqliteStore::open_platform_history_read_only(&path)
                }
                None => SqliteStore::open_history_read_only(&path),
            }
            .map_err(|error| format!("workflow-stats: {error}"))?;
            let record =
                bridge_core::workflow_history::WorkflowHistoryStore::attempt(&store, &attempt_id)
                    .await
                    .map_err(|error| format!("workflow-stats: {error}"))?
                    .ok_or(WorkflowStatsCliError::AttemptNotFound)?;
            if parsed.json {
                println!("{}", serde_json::to_string_pretty(&record)?);
            } else {
                println!("attempt_id: {}", attempt_id.as_str());
                println!(
                    "status: {}",
                    if record.terminal.is_some() {
                        "terminal"
                    } else {
                        "active"
                    }
                );
                println!("record: {}", serde_json::to_string(&record)?);
            }
        }
        WorkflowStatsAction::SetPinned { attempt_id, pinned } => {
            let store = match allocation_kind {
                Some(bridge_store::sqlite::HistoryAllocationKind::Configured) => {
                    SqliteStore::open_configured_history_admin(&path)
                }
                Some(bridge_store::sqlite::HistoryAllocationKind::Platform) => {
                    SqliteStore::open_platform_history_admin(&path)
                }
                None => SqliteStore::open_history_admin(&path),
            }
            .map_err(|error| format!("workflow-stats: {error}"))?;
            let changed = bridge_core::workflow_history::WorkflowHistoryStore::set_pinned(
                &store,
                &attempt_id,
                pinned,
            )
            .await
            .map_err(|error| format!("workflow-stats: {error}"))?;
            if parsed.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "attempt_id": attempt_id,
                        "pinned": pinned,
                        "changed": changed,
                    }))?
                );
            } else {
                println!("attempt_id: {}", attempt_id.as_str());
                println!("pinned: {pinned}");
                println!("changed: {changed}");
            }
        }
        WorkflowStatsAction::Report => {
            let end_ms = parsed
                .end_ms
                .unwrap_or_else(bridge_core::task_store::system_wall_now_ms);
            let start_ms = parsed.start_ms.unwrap_or_else(|| {
                end_ms.saturating_sub(
                    bridge_core::workflow_history::RETENTION_DAYS * 24 * 60 * 60 * 1000,
                )
            });
            let store = match allocation_kind {
                Some(bridge_store::sqlite::HistoryAllocationKind::Configured) => {
                    SqliteStore::open_configured_history_read_only(&path)
                }
                Some(bridge_store::sqlite::HistoryAllocationKind::Platform) => {
                    SqliteStore::open_platform_history_read_only(&path)
                }
                None => SqliteStore::open_history_read_only(&path),
            }
            .map_err(|error| format!("workflow-stats: {error}"))?;
            let rows = bridge_core::workflow_history::WorkflowHistoryStore::completed_between(
                &store, start_ms, end_ms,
            )
            .await
            .map_err(|error| format!("workflow-stats: {error}"))?;
            let report = bridge_core::workflow_history::report(start_ms, end_ms, &rows);
            if parsed.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("window_ms: {}..{}", report.start_ms, report.end_ms);
                println!("sample_count: {}", report.sample_count);
                println!(
                    "calibration_sample_count: {}",
                    report.calibration_sample_count
                );
                println!("partitions: {}", serde_json::to_string(&report.partitions)?);
                println!("excluded: {}", serde_json::to_string(&report.excluded)?);
                println!("work_ms: {}", serde_json::to_string(&report.work_ms)?);
                println!(
                    "end_to_end_ms: {}",
                    serde_json::to_string(&report.end_to_end_ms)?
                );
                println!("sufficient: {}", report.sufficient);
                println!("recommendation: {}", report.recommendation);
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// `models` subcommand — list each agent's advertised models/effort/modes (probed live)
// ---------------------------------------------------------------------------

const MODELS_USAGE: &str = "\
usage: a2a-bridge models [--config <path>] [--agent <id>] [--match <substring>]... [--json]
  List each configured agent's advertised models (+ effort levels + modes), probed live host-side.
  Pass models only when model_configurable=true; effort/mode only when those lists are present.
  `fork` (JSON key `fork`, true) appears only for a host agent whose adapter advertised session/fork:
  a served message may then branch an idle context of that agent with a2a-bridge.fork_from.
  --config <path>  registry config (default: ./a2a-bridge.toml)
  --agent <id>     show only this agent
  --match <text>   keep advertised model IDs containing text (repeatable OR, case-insensitive)
  --json           emit an agent map; successful values match the card's agent-models shape, while
                   failed probes are explicit {available:false,failure:{...}} records. Failure detail
                   is in failure.phase/category/error/diagnostic; dynamic text is bounded and redacted";

struct ModelsArgs {
    matches: Vec<String>,
    config: Option<String>,
    agent: Option<String>,
    json: bool,
}

fn parse_models_args(args: &[String]) -> Result<ModelsArgs, BoxError> {
    let mut matches = Vec::new();
    let mut config: Option<String> = None;
    let mut agent: Option<String> = None;
    let mut json = false;
    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--config" => {
                config = Some(
                    iter.next()
                        .ok_or("models: --config requires a value")?
                        .clone(),
                );
            }
            "--agent" => {
                agent = Some(
                    iter.next()
                        .ok_or("models: --agent requires a value")?
                        .clone(),
                );
            }
            "--match" => matches.push(
                iter.next()
                    .ok_or("models: --match requires a value")?
                    .clone(),
            ),
            "--json" => json = true,
            other => {
                return Err(format!("models: unknown flag {other:?}\n{MODELS_USAGE}").into());
            }
        }
    }
    Ok(ModelsArgs {
        matches,
        config,
        agent,
        json,
    })
}

/// Render every configured probe target. Successful values retain the exact Agent Card capability
/// shape; a failed target gets an additive CLI-only record instead of disappearing.
/// `[worktrees]` wraps every host agent in a decorator that does not fork, so none of them can: the
/// catalog reports what the served agents can do, not what their adapters advertise.
fn mask_fork_for_worktrees(
    catalog: &mut bridge_core::catalog::ModelCatalog,
    worktrees_enabled: bool,
) {
    if worktrees_enabled {
        for caps in catalog.values_mut() {
            caps.fork = false;
        }
    }
}

fn catalog_report_to_json(
    entries: &[(String, AgentEntry)],
    report: &catalog_probe::CatalogProbeReport,
    matches: &[String],
) -> serde_json::Value {
    let agents: serde_json::Map<String, serde_json::Value> = entries
        .iter()
        .map(|(id, _)| {
            let value = if let Some(caps) = report.catalog.get(id) {
                let mut value = bridge_core::catalog::caps_to_json(caps);
                if let Some(models) = value.get_mut("models") {
                    let mut catalog = bridge_core::catalog::ModelCatalog::from([(
                        id.clone(),
                        bridge_core::catalog::sanitize_model_caps(caps.clone()),
                    )]);
                    filter_catalog_models(&mut catalog, matches);
                    *models = serde_json::json!(catalog[id].models);
                }
                value
            } else {
                let failure = report
                    .failures
                    .get(id)
                    .expect("every probe target has either capabilities or a failure");
                serde_json::json!({
                    "available": false,
                    "failure": failure,
                })
            };
            (id.clone(), value)
        })
        .collect();
    serde_json::Value::Object(agents)
}

/// Filter only the advertised values. Current/configurable identity, capabilities and failures
/// describe the probe and stay unchanged even when no values match.
fn filter_catalog_models(catalog: &mut bridge_core::catalog::ModelCatalog, matches: &[String]) {
    if matches.is_empty() {
        return;
    }
    let matches: Vec<_> = matches.iter().map(|s| s.to_lowercase()).collect();
    for caps in catalog.values_mut() {
        caps.models.retain(|model| {
            let model = model.to_lowercase();
            matches.iter().any(|needle| model.contains(needle))
        });
    }
}

async fn models_cmd(args: &[String]) -> Result<(), BoxError> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{MODELS_USAGE}");
        return Ok(());
    }
    bridge_observ::init();
    let parsed = parse_models_args(args)?;
    let config_path = parsed
        .config
        .clone()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(CONFIG_PATH));
    let raw = std::fs::read_to_string(&config_path)
        .map_err(|e| format!("models: cannot read config {:?}: {e}", config_path))?;
    let cfg = config::RegistryConfig::parse(&raw)
        .map_err(|e| format!("models: config parse error: {e}"))?;
    let worktrees_enabled = cfg.worktrees.as_ref().is_some_and(|w| w.enabled);
    let snapshot = cfg
        .into_snapshot()
        .map_err(|e| format!("models: registry snapshot error: {e}"))?;
    // (id, entry) pairs, optionally filtered to one agent. Probing is on-demand (separate process from
    // serve, so always live). The server catalog degrades per-agent; this CLI retains each failure.
    let entries: Vec<(String, AgentEntry)> = snapshot
        .entries
        .iter()
        .map(|e| (e.id.as_str().to_string(), e.clone()))
        .filter(|(id, _)| parsed.agent.as_ref().is_none_or(|want| want == id))
        .collect();
    if entries.is_empty() {
        if let Some(want) = &parsed.agent {
            return Err(format!("models: no agent {want:?} in {config_path:?}").into());
        }
        return Err(format!("models: no agents configured in {config_path:?}").into());
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/tmp"));
    let mut report = catalog_probe::probe_all_report(&entries, &cwd).await;
    mask_fork_for_worktrees(&mut report.catalog, worktrees_enabled);
    let json_report = catalog_report_to_json(&entries, &report, &parsed.matches);
    filter_catalog_models(&mut report.catalog, &parsed.matches);
    if parsed.json {
        println!("{}", serde_json::to_string_pretty(&json_report)?);
    } else {
        for (id, _) in &entries {
            match report.catalog.get(id) {
                Some(caps) => {
                    let current = caps.current_model.as_deref().unwrap_or("?");
                    let configurable = if caps.models.is_empty() || caps.model_configurable {
                        ""
                    } else {
                        "; model override unavailable"
                    };
                    println!(
                        "{id}: {}  (current: {current}{configurable})",
                        caps.models.join(", ")
                    );
                    if !caps.effort_levels.is_empty() {
                        println!("    effort: {}", caps.effort_levels.join(", "));
                    }
                    if !caps.modes.is_empty() {
                        println!("    modes:  {}", caps.modes.join(", "));
                    }
                    if caps.fork {
                        println!("    fork:   yes");
                    }
                }
                None => {
                    let failure = report
                        .failures
                        .get(id)
                        .expect("every probe target has either capabilities or a failure");
                    println!("{id}: unavailable ({})", failure.cli_message());
                }
            }
        }
    }
    // A specifically requested configured agent must never report an empty-success result. Render the
    // machine-readable record first, then return nonzero with the same bounded safe cause on stderr.
    if let Some(failure) = parsed.agent.as_ref().and_then(|id| report.failures.get(id)) {
        return Err(failure.cli_message().into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// A2A client helpers: submit + task get/list/cancel + batch
// ---------------------------------------------------------------------------

fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(|s| s.as_str())
}

/// Generic loopback JSON-RPC call against a running `serve`.
///
/// Delegates transport to `A2aClient::loopback(url).rpc(...)` (no Authorization,
/// no total timeout) and maps `ClientError` back to the exact user-facing
/// strings. Result-shape interpretation (`v["result"]`, `v["error"]`) stays in
/// the individual callers.
async fn rpc_call(
    url: &str,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, BoxError> {
    A2aClient::loopback(url)
        .rpc(method, params)
        .await
        .map_err(|e| -> BoxError {
            match e {
                ClientError::Transport(_) => {
                    format!("cannot reach serve at {url} — is `a2a-bridge serve` running? ({e})")
                        .into()
                }
                ClientError::Decode(_) => format!("bad response: {e}").into(),
                // rpc() parses the body regardless of status, so a Status error is only a
                // non-JSON non-success body (e.g. a 500 HTML page). Surface it verbatim.
                ClientError::Status { .. } => e.to_string().into(),
            }
        })
}

const RUN_BATCH_USAGE: &str = "\
usage: a2a-bridge run-batch <workflow> --manifest <file> [--concurrency K] [--detach] [--url <url>]

Submit a batch to a running a2a-bridge serve. The manifest is TOML:
  [[item]]
  id = \"optional-item-id\"
  input = \"inline prompt\"
  session_cwd = \"/optional/repo\"

Use input_file instead of input to inline file contents relative to the manifest directory.

Each item input is a typed task-spec (YAML front-matter `task-type` + a markdown body),
validated before the batch is created. See `a2a-bridge task-spec schema`; scaffold one with
`a2a-bridge task-spec template <type>` (`freeform` is the catch-all).";

const BATCH_USAGE: &str = "\
usage: a2a-bridge batch status <batch-id> [--url <url>]
       a2a-bridge batch list [--url <url>]
       a2a-bridge batch cancel <batch-id> [--url <url>]";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct BatchWireItem {
    item_id: String,
    input: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_cwd: Option<String>,
}

#[derive(serde::Deserialize)]
struct BatchManifest {
    #[serde(default)]
    item: Vec<BatchManifestItem>,
}

#[derive(serde::Deserialize)]
struct BatchManifestItem {
    id: Option<String>,
    input: Option<String>,
    input_file: Option<String>,
    session_cwd: Option<String>,
}

fn parse_batch_manifest(toml_str: &str, base_dir: &Path) -> Result<Vec<BatchWireItem>, BoxError> {
    let manifest: BatchManifest =
        toml::from_str(toml_str).map_err(|e| format!("run-batch: invalid manifest TOML: {e}"))?;
    if manifest.item.is_empty() {
        return Err("run-batch: manifest must contain at least one [[item]]".into());
    }

    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(manifest.item.len());
    for (idx, item) in manifest.item.into_iter().enumerate() {
        let item_id = item.id.unwrap_or_else(|| idx.to_string());
        if item_id.is_empty() {
            return Err("run-batch: item id must not be empty".into());
        }
        if !seen.insert(item_id.clone()) {
            return Err(format!("run-batch: duplicate item id {item_id:?}").into());
        }
        let input = match (item.input, item.input_file) {
            (Some(_), Some(_)) => {
                return Err(format!(
                    "run-batch: item {item_id:?} must set exactly one of input/input_file"
                )
                .into());
            }
            (None, None) => {
                return Err(format!(
                    "run-batch: item {item_id:?} must set exactly one of input/input_file"
                )
                .into());
            }
            (Some(input), None) => input,
            (None, Some(input_file)) => {
                let path = base_dir.join(input_file);
                std::fs::read_to_string(&path)
                    .map_err(|e| format!("run-batch: cannot read input_file {path:?}: {e}"))?
            }
        };
        out.push(BatchWireItem {
            item_id,
            input,
            session_cwd: item.session_cwd,
        });
    }
    Ok(out)
}

struct RunBatchArgs {
    workflow: String,
    manifest: PathBuf,
    concurrency: Option<u32>,
    detach: bool,
    url: String,
}

fn parse_run_batch_args(args: &[String]) -> Result<RunBatchArgs, BoxError> {
    let mut positionals = Vec::new();
    let mut manifest = None;
    let mut concurrency = None;
    let mut detach = false;
    let mut url = "http://127.0.0.1:8080".to_string();
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--manifest" => {
                idx += 1;
                manifest = Some(PathBuf::from(
                    args.get(idx)
                        .ok_or("run-batch: --manifest requires a value")?,
                ));
                idx += 1;
            }
            "--concurrency" => {
                idx += 1;
                let raw = args
                    .get(idx)
                    .ok_or("run-batch: --concurrency requires a value")?;
                concurrency = Some(
                    raw.parse::<u32>()
                        .map_err(|e| format!("run-batch: invalid --concurrency {raw:?}: {e}"))?,
                );
                idx += 1;
            }
            "--detach" => {
                detach = true;
                idx += 1;
            }
            "--url" => {
                idx += 1;
                url = args
                    .get(idx)
                    .ok_or("run-batch: --url requires a value")?
                    .clone();
                idx += 1;
            }
            other if other.starts_with("--") => {
                return Err(format!("run-batch: unknown flag {other:?}\n{RUN_BATCH_USAGE}").into());
            }
            other => {
                positionals.push(other.to_string());
                idx += 1;
            }
        }
    }
    if positionals.len() != 1 {
        return Err(format!(
            "run-batch: expected exactly one <workflow>, got {}\n{RUN_BATCH_USAGE}",
            positionals.len()
        )
        .into());
    }
    let manifest = manifest
        .ok_or_else(|| format!("run-batch: --manifest <file> is required\n{RUN_BATCH_USAGE}"))?;
    Ok(RunBatchArgs {
        workflow: positionals.remove(0),
        manifest,
        concurrency,
        detach,
        url,
    })
}

fn rpc_result(v: serde_json::Value, label: &str) -> Result<serde_json::Value, BoxError> {
    if let Some(err) = v.get("error") {
        return Err(format!("{label} failed: {err}").into());
    }
    Ok(v.get("result").cloned().unwrap_or(serde_json::Value::Null))
}

fn batch_status_text(summary: &serde_json::Value) -> String {
    let status = summary["status"].as_str().unwrap_or("?");
    let running = summary["running"].as_u64().unwrap_or(0);
    let pending = summary["pending"].as_u64().unwrap_or(0);
    if status == "working" && running == 0 && pending == 0 {
        "settling…".to_string()
    } else {
        status.to_string()
    }
}

fn batch_rollup(summary: &serde_json::Value) -> String {
    format!(
        "{}  ok={} failed={} canceled={} running={} pending={}",
        batch_status_text(summary),
        summary["ok"].as_u64().unwrap_or(0),
        summary["failed"].as_u64().unwrap_or(0),
        summary["canceled"].as_u64().unwrap_or(0),
        summary["running"].as_u64().unwrap_or(0),
        summary["pending"].as_u64().unwrap_or(0)
    )
}

fn batch_is_terminal(summary: &serde_json::Value) -> bool {
    matches!(
        summary["status"].as_str(),
        Some("completed" | "failed" | "canceled")
    )
}

async fn batch_status(url: &str, id: &str) -> Result<serde_json::Value, BoxError> {
    let v = rpc_call(url, "BatchStatus", serde_json::json!({ "id": id })).await?;
    rpc_result(v, "batch status")
}

async fn poll_batch(url: &str, id: &str) -> Result<(), BoxError> {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    let mut ctrl_c = Box::pin(tokio::signal::ctrl_c());
    loop {
        tokio::select! {
            _ = &mut ctrl_c => return Ok(()),
            _ = interval.tick() => {
                let summary = batch_status(url, id).await?;
                println!("{}", batch_rollup(&summary));
                if batch_is_terminal(&summary) {
                    return Ok(());
                }
            }
        }
    }
}

async fn run_batch_cmd(args: &[String]) -> Result<(), BoxError> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{RUN_BATCH_USAGE}");
        return Ok(());
    }
    let parsed = parse_run_batch_args(args)?;
    let raw = std::fs::read_to_string(&parsed.manifest)
        .map_err(|e| format!("run-batch: cannot read manifest {:?}: {e}", parsed.manifest))?;
    let base = parsed
        .manifest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let items = parse_batch_manifest(&raw, base)?;
    let mut params = serde_json::json!({
        "workflow": parsed.workflow,
        "items": items,
    });
    if let Some(concurrency) = parsed.concurrency {
        params["concurrency"] = serde_json::json!(concurrency);
    }
    let result = rpc_result(
        rpc_call(&parsed.url, "RunBatch", params).await?,
        "run-batch",
    )?;
    let batch_id = result["batchId"]
        .as_str()
        .ok_or("run-batch: response missing result.batchId")?
        .to_string();
    println!("{batch_id}");
    if !parsed.detach {
        poll_batch(&parsed.url, &batch_id).await?;
    }
    Ok(())
}

async fn batch_cmd(args: &[String]) -> Result<(), BoxError> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{BATCH_USAGE}");
        return Ok(());
    }
    let sub = args
        .first()
        .map(|s| s.as_str())
        .ok_or_else(|| format!("batch: missing subcommand (status|list|cancel)\n{BATCH_USAGE}"))?;
    let url = flag(args, "--url").unwrap_or("http://127.0.0.1:8080");
    match sub {
        "status" => {
            let id = args
                .get(1)
                .cloned()
                .ok_or("batch status: missing <batch-id>")?;
            let summary = batch_status(url, &id).await?;
            println!("{}", batch_rollup(&summary));
        }
        "list" => {
            let result = rpc_result(
                rpc_call(url, "BatchList", serde_json::json!({})).await?,
                "batch list",
            )?;
            for batch in result["batches"].as_array().cloned().unwrap_or_default() {
                println!(
                    "{}\t{}\t{}",
                    batch["id"].as_str().unwrap_or("?"),
                    batch["workflow"].as_str().unwrap_or("?"),
                    batch_rollup(&batch)
                );
            }
        }
        "cancel" => {
            let id = args
                .get(1)
                .cloned()
                .ok_or("batch cancel: missing <batch-id>")?;
            let result = rpc_result(
                rpc_call(url, "CancelBatch", serde_json::json!({ "id": id })).await?,
                "batch cancel",
            )?;
            println!("{}", result["canceled"].as_bool().unwrap_or(false));
        }
        other => return Err(format!("batch: unknown subcommand {other:?}\n{BATCH_USAGE}").into()),
    }
    Ok(())
}

const SUBMIT_USAGE: &str = "\
usage: a2a-bridge submit [skill] --input <file> [--url <url>] [--context <id>] [--fork-from <id> | --handoff-from <id>]
                         [--agent <id>] [--model <m>] [--effort <e>] [--mode <m>] [--cwd <dir>]
                         [--heartbeat-secs <n> | --no-heartbeat]

Send one unary message to a running a2a-bridge serve and print the response text.
  [skill]         optional skill/workflow name (the first non-flag argument)
  --input <file>  message body to send (required)
  --url <url>     serve URL (default: http://127.0.0.1:8080)
  --context <id>  reuse an existing contextId (continues that warm session)
  --handoff-from <id>  send a visible transcript and handoff note to a new --context on another --agent.
  --fork-from <id>  branch the idle warm context <id> into a NEW context that starts with a copy
                  of its history (sets a2a-bridge.fork_from). --context names the new context
                  (it must be unused); without it the server allocates one and submit prints
                  `context_id=<id>`. The source is untouched. Refused, with a stable reason, when
                  the source is unknown, busy or expired, the target is in use, or the agent's
                  adapter or backend cannot fork (see `a2a-bridge models`: `fork`)
  --agent <id>    route to a specific agent id
  --model <m>     override the agent model for this message
  --effort <e>    override the reasoning effort for this message
  --mode <m>      override the agent mode for this message
  --cwd <dir>     override the session cwd for this message
  --heartbeat-secs <n>  print a [heartbeat] line on stderr every n seconds while waiting
                  (default 60, or A2A_BRIDGE_HEARTBEAT_SECS; 0 disables). While it is on the
                  turn is watched: it dies with this client and has no default 2 h work cutoff
  --no-heartbeat  no heartbeat; the turn keeps the 2 h work cutoff (for scripts)
  --usage-config <path> | --usage-store <absolute-path>  select a local reporting ledger";

/// The bridge-private request key that forks the named warm context into the request's new one.
const FORK_FROM_KEY: &str = "a2a-bridge.fork_from";

/// The new context a `submit --fork-from` turn ran in, which the server may have allocated.
/// Without `--fork-from` the output is unchanged from a plain submit.
fn forked_context_id<'a>(args: &[String], reply: &'a serde_json::Value) -> Option<&'a str> {
    flag(args, "--fork-from")?;
    reply["result"]["task"]["contextId"].as_str()
}

fn submit_failure_message(error: &serde_json::Value) -> &str {
    error
        .pointer("/data/deepest_cause")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            error
                .pointer("/data/code")
                .and_then(serde_json::Value::as_str)
        })
        .or_else(|| error.get("message").and_then(serde_json::Value::as_str))
        .unwrap_or("request failed")
}

async fn submit_cmd(args: &[String]) -> Result<(), BoxError> {
    let (args, selection) = usage::client_args(args);
    let identity = bridge_core::ids::AttemptIdentity::initial()?;
    let result = submit_cmd_inner(&args, &identity).await;
    usage::print_selected(&selection, identity.execution_id.as_str()).await;
    result
}

fn validate_handoff_args(args: &[String]) -> Result<(), BoxError> {
    if args.iter().any(|a| a == "--handoff-from")
        && (args.iter().any(|a| a == "--fork-from")
            || ["--handoff-from", "--context", "--agent"]
                .iter()
                .any(|key| {
                    args.iter().filter(|a| a == key).count() != 1
                        || flag(args, key)
                            .is_none_or(|v| v.trim().is_empty() || v.starts_with("--"))
                }))
    {
        return Err("submit: handoff requires one --handoff-from, --context and --agent, without --fork-from".into());
    }
    Ok(())
}

async fn submit_cmd_inner(
    args: &[String],
    identity: &bridge_core::ids::AttemptIdentity,
) -> Result<(), BoxError> {
    let heartbeat = heartbeat::heartbeat_interval(
        args,
        std::env::var(heartbeat::HEARTBEAT_ENV).ok().as_deref(),
    )
    .map_err(|error| format!("submit: {error}"))?;
    let args = &heartbeat::strip_heartbeat_flags(args);
    println!("execution_id={}", identity.execution_id.as_str());
    println!("attempt_id={}", identity.attempt_id.as_str());
    std::io::Write::flush(&mut std::io::stdout())
        .map_err(|error| format!("submit: cannot flush attempt locator: {error}"))?;
    validate_handoff_args(args)?;
    let input_path = flag(args, "--input").ok_or("submit: --input <file> required")?;
    let url = flag(args, "--url").unwrap_or("http://127.0.0.1:8080");
    let text = std::fs::read_to_string(input_path)?;
    let message = submit_message(args, identity, text, heartbeat.is_some());
    // Unary SEND_MESSAGE stays the one request whose answer is the output; the heartbeat
    // races it on stderr, polling the turn's liveness under the task id (the execution id).
    let beat = heartbeat::spawn_heartbeat(
        heartbeat,
        heartbeat::rpc_poller(url.to_owned(), identity.execution_id.as_str().to_owned()),
        None,
    );
    let v = rpc_call(
        url,
        a2a::methods::SEND_MESSAGE,
        serde_json::json!({ "message": message }),
    )
    .await;
    drop(beat);
    let v = v?;
    if let Some(err) = v.get("error") {
        return Err(format!("submit failed: {}", submit_failure_message(err)).into());
    }
    if let Some(context) = forked_context_id(args, &v) {
        println!("context_id={context}");
    }
    let out = v["result"]["artifact"]["text"]
        .as_str()
        .or_else(|| {
            v["result"]["artifacts"]
                .as_array()
                .and_then(|artifacts| artifacts.iter().find_map(artifact_text))
        })
        .or_else(|| v["result"]["task"]["id"].as_str())
        .unwrap_or("ok");
    println!("{out}");
    Ok(())
}

/// The `submit` message. Its metadata carries the attempt identity, the route and overrides,
/// and, while the heartbeat is on, `a2a-bridge.client_watching=true`: this client waits on the
/// unary turn and the turn dies with it, so the server drops its default 2 h work cutoff.
fn submit_message(
    args: &[String],
    identity: &bridge_core::ids::AttemptIdentity,
    text: String,
    heartbeat_on: bool,
) -> serde_json::Map<String, serde_json::Value> {
    let mut md = serde_json::Map::new();
    md.insert(
        "a2a-bridge.execution_id".into(),
        identity.execution_id.as_str().into(),
    );
    md.insert(
        "a2a-bridge.attempt_id".into(),
        identity.attempt_id.as_str().into(),
    );
    let flagvals: std::collections::HashSet<&str> = [
        "--input",
        "--url",
        "--context",
        "--fork-from",
        "--handoff-from",
        "--agent",
        "--model",
        "--effort",
        "--mode",
        "--cwd",
    ]
    .iter()
    .filter_map(|f| flag(args, f))
    .collect();
    let skill = args
        .iter()
        .find(|a| !a.starts_with("--") && !flagvals.contains(a.as_str()))
        .cloned();
    if let Some(s) = &skill {
        md.insert("a2a-bridge.skill".into(), s.clone().into());
    }
    for (f, key) in [
        ("--fork-from", FORK_FROM_KEY),
        ("--handoff-from", "a2a-bridge.handoff_from"),
        ("--agent", "a2a-bridge.agent"),
        ("--model", "a2a-bridge.model"),
        ("--effort", "a2a-bridge.effort"),
        ("--mode", "a2a-bridge.mode"),
        ("--cwd", "a2a-bridge.cwd"),
    ] {
        if let Some(v) = flag(args, f) {
            md.insert(key.into(), v.into());
        }
    }
    if heartbeat_on {
        md.insert(
            bridge_coordinator::params::CLIENT_WATCHING_KEY.into(),
            "true".into(),
        );
    }
    let mut message = serde_json::Map::new();
    message.insert("text".into(), text.into());
    message.insert("metadata".into(), serde_json::Value::Object(md));
    message.insert("taskId".into(), identity.execution_id.as_str().into());
    if let Some(c) = flag(args, "--context") {
        message.insert("contextId".into(), c.into());
    }
    message
}

fn artifact_text(artifact: &serde_json::Value) -> Option<&str> {
    artifact["parts"]
        .as_array()
        .and_then(|parts| parts.iter().find_map(|part| part["text"].as_str()))
}

const TASK_USAGE: &str = "\
usage: a2a-bridge task get <id> [--url <url>]
       a2a-bridge task list [--limit <n>] [--url <url>]
       a2a-bridge task cancel <id> [--url <url>]
       a2a-bridge task watch <id> [--from <seq>] [--url <url>]

Durable task store against a running a2a-bridge serve (default url http://127.0.0.1:8080).
  get <id>     print the task record as JSON
  list         list tasks, newest first (--limit, default 50)
  cancel <id>  request cancellation; prints the task record as JSON
  watch <id>   stream the task's progress over SSE (--from <seq> resumes after a cursor)";

async fn task_cmd(args: &[String]) -> Result<(), BoxError> {
    let sub = args
        .first()
        .map(|s| s.as_str())
        .ok_or("task: missing subcommand (get|list|cancel|watch)")?;
    let url = flag(args, "--url").unwrap_or("http://127.0.0.1:8080");
    match sub {
        "get" => {
            let id = args.get(1).cloned().ok_or("task get: missing <id>")?;
            let v = rpc_call(
                url,
                a2a::methods::GET_TASK,
                serde_json::json!({ "taskId": id }),
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&v["result"]["task"])?);
        }
        "list" => {
            let limit: u64 = flag(args, "--limit")
                .and_then(|s| s.parse().ok())
                .unwrap_or(50);
            let v = rpc_call(
                url,
                a2a::methods::LIST_TASKS,
                serde_json::json!({ "limit": limit }),
            )
            .await?;
            if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
                return Err(format!("task list failed: {err}").into());
            }
            let tasks = v
                .pointer("/result/tasks")
                .and_then(|t| t.as_array())
                .ok_or("task list failed: response missing result.tasks array")?;
            for t in tasks {
                println!(
                    "{}\t{}\t{}",
                    t["id"].as_str().unwrap_or("?"),
                    t["state"].as_str().unwrap_or("?"),
                    t["workflow"].as_str().unwrap_or("?")
                );
            }
        }
        "cancel" => {
            let id = args.get(1).cloned().ok_or("task cancel: missing <id>")?;
            let v = rpc_call(
                url,
                a2a::methods::CANCEL_TASK,
                serde_json::json!({ "taskId": id }),
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&v["result"]["task"])?);
        }
        "watch" => {
            let id = args.get(1).cloned().ok_or("task watch: missing <id>")?;
            let from: Option<i64> = flag(args, "--from").and_then(|s| s.parse().ok());
            task_watch_cmd(url, &id, from).await?;
        }
        other => return Err(format!("task: unknown subcommand {other:?}").into()),
    }
    Ok(())
}

const SESSION_USAGE: &str = "\
usage: a2a-bridge session list [--url <url>] [--admin-token-env <ENV>]
       a2a-bridge session status <contextId> [--url <url>]
       a2a-bridge session handoff-preview <contextId> [--url <url>]
       a2a-bridge session release <contextId> [--url <url>]
       a2a-bridge session cancel <contextId> [--url <url>]
       a2a-bridge session clear <contextId> [--force] [--url <url>]
       a2a-bridge session compact <contextId> [--url <url>]
       a2a-bridge session inject <contextId> --input <file> [--append] [--dedupe <key>] [--url <url>]
       a2a-bridge session permit <requestId> --context <contextId> --generation <n> --op <operationId>
                      (--approve | --deny | --modify <optionId> | --escalate)
                      [--option <id>] [--reason <text>] [--url <url>]

Warm session control against a running a2a-bridge serve (default url http://127.0.0.1:8080).
  handoff-preview         export the sensitive note and transcript seed for <contextId>
  status|release|cancel   inspect / free / abort the warm session for <contextId>
  clear                   reset to a fresh generation (--force overrides a live-turn guard)
  compact                 summarize + reset, seeding the summary as the next turn's prefix
  inject                  queue --input text to prepend (default) or append to the next turn
  permit                  resolve a pending interactive permission request";

async fn session_cmd(args: &[String]) -> Result<(), BoxError> {
    let sub = args
        .first()
        .map(|s| s.as_str())
        .ok_or("session: missing subcommand (list|status|handoff-preview|release|cancel|clear|compact|inject|permit)")?;
    let url = flag(args, "--url").unwrap_or("http://127.0.0.1:8080");
    let (method, params) = build_session_rpc(args)?;
    let admin_token = if let Some(env_name) = flag(args, "--admin-token-env") {
        let value = std::env::var(env_name)
            .map_err(|_| format!("session {sub}: admin token env var {env_name:?} is not set"))?;
        if value.is_empty() {
            return Err(format!("session {sub}: admin token env var {env_name:?} is empty").into());
        }
        Some(value)
    } else if sub == "list" {
        std::env::var("A2A_BRIDGE_ADMIN_TOKEN")
            .ok()
            .filter(|v| !v.is_empty())
    } else {
        None
    };
    let v = match admin_token {
        Some(token) => rpc_call_with_bearer(url, &token, method, params).await?,
        None => rpc_call(url, method, params).await?,
    };
    if let Some(err) = v.get("error") {
        return Err(format!("session {sub} failed: {err}").into());
    }
    println!("{}", serde_json::to_string_pretty(&v["result"])?);
    Ok(())
}

async fn rpc_call_with_bearer(
    url: &str,
    bearer: &str,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, BoxError> {
    A2aClient::new(url, bearer, std::time::Duration::from_secs(30))
        .rpc(method, params)
        .await
        .map_err(|e| -> BoxError {
            match e {
                ClientError::Transport(_) => {
                    format!("cannot reach serve at {url} — is `a2a-bridge serve` running? ({e})")
                        .into()
                }
                ClientError::Decode(_) => format!("bad response: {e}").into(),
                ClientError::Status { .. } => e.to_string().into(),
            }
        })
}

fn build_session_rpc(args: &[String]) -> Result<(&'static str, serde_json::Value), BoxError> {
    let sub = args
        .first()
        .map(|s| s.as_str())
        .ok_or("session: missing subcommand (list|status|handoff-preview|release|cancel|clear|compact|inject|permit)")?;
    match sub {
        "list" => Ok(("SessionList", serde_json::json!({}))),
        "status" | "handoff-preview" | "release" | "cancel" | "clear" | "compact" => {
            let ctx = args.get(1).cloned().ok_or("session: missing <contextId>")?;
            let method = match sub {
                "status" => "SessionStatus",
                "handoff-preview" => "SessionHandoffPreview",
                "release" => "SessionRelease",
                "cancel" => "SessionCancel",
                "clear" => "SessionClear",
                "compact" => "SessionCompact",
                _ => unreachable!(),
            };
            let force = args.iter().any(|a| a == "--force");
            let params = if sub == "clear" {
                serde_json::json!({ "contextId": ctx, "force": force })
            } else {
                serde_json::json!({ "contextId": ctx })
            };
            Ok((method, params))
        }
        "inject" => build_session_inject_rpc(args),
        "permit" => build_session_permit_rpc(args),
        other => Err(format!("session: unknown subcommand {other:?}").into()),
    }
}

fn build_session_inject_rpc(
    args: &[String],
) -> Result<(&'static str, serde_json::Value), BoxError> {
    let ctx = args
        .get(1)
        .cloned()
        .ok_or("session inject: missing <contextId>")?;
    let input_path = flag(args, "--input").ok_or("session inject: --input <file> required")?;
    let text = std::fs::read_to_string(input_path)?;
    let mut params = serde_json::json!({
        "contextId": ctx,
        "text": text,
        "mode": if args.iter().any(|a| a == "--append") {
            "append_next_turn"
        } else {
            "prepend_next_turn"
        }
    });
    if let Some(dedupe) = flag(args, "--dedupe") {
        params["dedupeKey"] = serde_json::Value::String(dedupe.to_string());
    }
    Ok(("SessionInject", params))
}

fn build_session_permit_rpc(
    args: &[String],
) -> Result<(&'static str, serde_json::Value), BoxError> {
    let request_id = args
        .get(1)
        .cloned()
        .ok_or("session permit: missing <requestId>")?;
    let context =
        flag(args, "--context").ok_or("session permit: --context <contextId> required")?;
    let generation: u64 = flag(args, "--generation")
        .ok_or("session permit: --generation <n> required")?
        .parse()
        .map_err(|_| "session permit: invalid --generation")?;
    let op = flag(args, "--op").ok_or("session permit: --op <operationId> required")?;
    let mut selected = Vec::new();
    if args.iter().any(|a| a == "--approve") {
        selected.push("approve");
    }
    if args.iter().any(|a| a == "--deny") {
        selected.push("deny");
    }
    if flag(args, "--modify").is_some() {
        selected.push("modify");
    }
    if args.iter().any(|a| a == "--escalate") {
        selected.push("escalate");
    }
    if selected.len() != 1 {
        return Err(
            "session permit: choose exactly one of --approve|--deny|--modify <id>|--escalate"
                .into(),
        );
    }

    let decision = match selected[0] {
        "approve" => {
            let mut d = serde_json::json!({ "decision": "approve" });
            if let Some(option) = flag(args, "--option") {
                d["optionId"] = serde_json::Value::String(option.to_string());
            }
            d
        }
        "deny" => {
            let mut d = serde_json::json!({ "decision": "deny" });
            if let Some(option) = flag(args, "--option") {
                d["optionId"] = serde_json::Value::String(option.to_string());
            }
            if let Some(reason) = flag(args, "--reason") {
                d["reason"] = serde_json::Value::String(reason.to_string());
            }
            d
        }
        "modify" => serde_json::json!({
            "decision": "modify",
            "optionId": flag(args, "--modify").expect("selected modify has a value")
        }),
        "escalate" => {
            let mut d = serde_json::json!({ "decision": "escalate" });
            if let Some(reason) = flag(args, "--reason") {
                d["reason"] = serde_json::Value::String(reason.to_string());
            }
            d
        }
        _ => unreachable!(),
    };

    Ok((
        "SessionPermit",
        serde_json::json!({
            "contextId": context,
            "generation": generation,
            "op": op,
            "requestId": request_id,
            "decision": decision
        }),
    ))
}

/// Execute `task watch <id> [--from <seq>]`: POSTs a SubscribeToTask JSON-RPC
/// request and streams the SSE response, printing each `data:` line to stdout.
/// Tracks the last `id:` value seen and prints a resume hint on stream close.
async fn task_watch_cmd(url: &str, id: &str, from: Option<i64>) -> Result<(), BoxError> {
    let reply = A2aClient::loopback(url)
        .subscribe_sse(
            a2a::methods::SUBSCRIBE_TO_TASK,
            serde_json::json!({ "id": id }),
            from.map(|cursor| cursor.to_string()),
        )
        .await
        .map_err(|e| {
            format!("cannot reach serve at {url} — is `a2a-bridge serve` running? ({e})")
        })?;

    let mut stream = match reply {
        StreamingReply::Events(stream) => stream,
        // The server declined to stream and answered with a unary JSON body.
        StreamingReply::Json(v) => {
            if let Some(err) = v.get("error") {
                return Err(format!("task watch failed: {err}").into());
            }
            return Err("task watch: expected SSE response, got JSON response".into());
        }
    };

    // Print each event's data payload; track the last `id:` for the resume hint.
    use futures::StreamExt;
    let mut last_id: Option<String> = None;

    while let Some(event) = stream.next().await {
        let event = event.map_err(|e| format!("task watch: stream error: {e}"))?;
        println!("{}", event.data);
        if let Some(seq) = event.id {
            last_id = Some(seq);
        }
    }

    // Print resume hint if we received at least one id: line.
    if let Some(seq) = last_id {
        eprintln!("# stream closed; resume with --from {seq}");
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// `serve --config` flag + `init` scaffold
// ---------------------------------------------------------------------------

/// Parse the `serve` subcommand's flags. Only `--config <path>` is accepted;
/// any other token errors (so a typo'd flag is not silently ignored).
fn serve_config_flag(args: &[String]) -> Result<Option<PathBuf>, BoxError> {
    let mut iter = args.iter();
    let mut config: Option<PathBuf> = None;
    while let Some(a) = iter.next() {
        match a.as_str() {
            "--config" => {
                config = Some(PathBuf::from(
                    iter.next().ok_or("serve: --config requires a <path>")?,
                ));
            }
            other => {
                return Err(format!("serve: unknown flag {other:?} (only --config <path>)").into());
            }
        }
    }
    Ok(config)
}

/// Resolve the config path shared by `serve` and `mcp`: an explicit `--config <path>` is a
/// PROMISE and must already exist; omitting it reads `./a2a-bridge.toml` (`CONFIG_PATH`),
/// which must ALSO already exist. Wave 3 removed the zero-config auto-write both callers used
/// to do on the implicit path — `a2a-bridge init` is now the only thing that writes a config,
/// so both branches share this one missing-config error + `init` hint.
fn require_config_path(explicit: Option<PathBuf>) -> Result<PathBuf, BoxError> {
    let p = explicit.unwrap_or_else(|| PathBuf::from(CONFIG_PATH));
    if !p.exists() {
        return Err(format!(
            "a2a-bridge: config not found at {}; run `a2a-bridge init` to create one",
            p.display()
        )
        .into());
    }
    Ok(p)
}

/// The review prompt files embedded in the binary so `init` is self-contained
/// (no bridge repo needed at runtime). `(relative-output-path, contents)`.
const INIT_PROMPTS: &[(&str, &str)] = &[
    (
        "prompts/review-sol-risk.md",
        include_str!("../../../prompts/review-sol-risk.md"),
    ),
    (
        "prompts/review-implement.md",
        include_str!("../../../prompts/review-implement.md"),
    ),
    (
        "prompts/review-implement-synth.md",
        include_str!("../../../prompts/review-implement-synth.md"),
    ),
    (
        "prompts/review-correctness.md",
        include_str!("../../../prompts/review-correctness.md"),
    ),
    (
        "prompts/review-architecture.md",
        include_str!("../../../prompts/review-architecture.md"),
    ),
    (
        "prompts/review-synth.md",
        include_str!("../../../prompts/review-synth.md"),
    ),
    (
        "prompts/spec-review-rigor.md",
        include_str!("../../../prompts/spec-review-rigor.md"),
    ),
    (
        "prompts/spec-review-soundness.md",
        include_str!("../../../prompts/spec-review-soundness.md"),
    ),
    (
        "prompts/spec-review-synth.md",
        include_str!("../../../prompts/spec-review-synth.md"),
    ),
    (
        "prompts/plan-review-exec.md",
        include_str!("../../../prompts/plan-review-exec.md"),
    ),
    (
        "prompts/plan-review-coverage.md",
        include_str!("../../../prompts/plan-review-coverage.md"),
    ),
    (
        "prompts/plan-review-synth.md",
        include_str!("../../../prompts/plan-review-synth.md"),
    ),
    (
        "prompts/design-executability.md",
        include_str!("../../../prompts/design-executability.md"),
    ),
    (
        "prompts/design-structure.md",
        include_str!("../../../prompts/design-structure.md"),
    ),
    (
        "prompts/design-synth.md",
        include_str!("../../../prompts/design-synth.md"),
    ),
];

const INIT_README: &str = include_str!("init-readme-template.md");

/// The agents `init` knows how to scaffold. `acp_cmd` is `Some` for process
/// (ACP) agents — those go into `allowed_cmds`; `None` for the non-process `api` agent.
fn known_init_agents() -> [(&'static str, Option<&'static str>); 5] {
    [
        ("kiro", Some("kiro-cli")),
        ("antigravity", Some("agy")),
        ("codex", Some("codex-acp")),
        ("claude", Some("claude-agent-acp")),
        ("api", None),
    ]
}

/// A TOML `[[agents]]` fragment for one known agent. The default Codex reviewer is
/// deliberately pinned to Sol/xhigh/read-only; the other fragments retain their
/// provider-appropriate defaults.
fn agent_fragment(name: &str) -> &'static str {
    match name {
        "antigravity" => r#"
# Sign in with agy before starting the bridge. Reuse the CLI profile and defaults.
[[agents]]
id = "antigravity"
cmd = "agy"
args = ["acp"]
pre_authenticated = true
"#,
        "kiro" => {
            "\n# kiro: local default (kiro-cli acp). Sign in with kiro-cli login if needed. ACP SDK 1.x can discover Kiro's\n# native model list, but cannot apply Kiro model pins unless the catalog marks\n# the agent `model_configurable: true`; leave model unpinned by default.\n[[agents]]\nid   = \"kiro\"\ncmd  = \"kiro-cli\"\nargs = [\"acp\"]\n"
        }
        "codex" => {
            "\n# codex: default code reviews use Sol/xhigh with a hard read-only sandbox. Run `codex login`\n# first; the existing login is ambient, so the bridge must not restart browser auth.\n[[agents]]\nid    = \"codex\"\ncmd   = \"codex-acp\"\npre_authenticated = true\nmodel = \"gpt-5.6-sol\"\neffort = \"xhigh\"\nmode = \"read-only\"\nargs = [\"-c\", \"sandbox_mode=\\\"read-only\\\"\", \"-c\", \"approval_policy=\\\"never\\\"\"]\n"
        }
        "claude" => {
            "\n# claude: subscription. `model` is validated against the advertised values and\n# applied. Fable ids are blocked by this bridge; use another advertised model.\n[[agents]]\nid    = \"claude\"\ncmd   = \"claude-agent-acp\"\nmodel = \"sonnet\"\n"
        }
        "api" => {
            "\n# api: OpenAI-compatible non-process backend. `api_key_env` is the NAME of an\n# env var holding the token (never the secret itself). Effort is not applied for api.\n[[agents]]\nid          = \"api\"\nkind        = \"api\"\nbase_url    = \"https://api.openai.com/v1\"\napi_key_env = \"OPENAI_API_KEY\"\nmodel       = \"gpt-4o-mini\"\n"
        }
        _ => "",
    }
}

/// The review workflows and their named prompt registry entries for `init` output.
/// All reference both `codex` and `claude`, so they're only emitted when both
/// are selected (else `load_workflows` would fail on a missing agent at boot).
const INIT_WORKFLOWS: &str = r#"
[[prompts]]
id = "review-sol-risk"
file = "prompts/review-sol-risk.md"
description = "single Sol review with real-world risk and repair triage"

[[prompts]]
id = "review-correctness"
file = "prompts/review-correctness.md"
description = "code-review correctness lens"

[[prompts]]
id = "review-architecture"
file = "prompts/review-architecture.md"
description = "code-review architecture lens"

[[prompts]]
id = "review-synth"
file = "prompts/review-synth.md"
description = "code-review synthesis prompt"

[[prompts]]
id = "review-implement"
file = "prompts/review-implement.md"
description = "shared implement-review prompt"

[[prompts]]
id = "review-implement-synth"
file = "prompts/review-implement-synth.md"
description = "implement-review synthesis prompt"

[[prompts]]
id = "spec-review-rigor"
file = "prompts/spec-review-rigor.md"
description = "spec-review rigor lens"

[[prompts]]
id = "spec-review-soundness"
file = "prompts/spec-review-soundness.md"
description = "spec-review soundness lens"

[[prompts]]
id = "spec-review-synth"
file = "prompts/spec-review-synth.md"
description = "spec-review synthesis prompt"

[[prompts]]
id = "plan-review-exec"
file = "prompts/plan-review-exec.md"
description = "plan-review executability lens"

[[prompts]]
id = "plan-review-coverage"
file = "prompts/plan-review-coverage.md"
description = "plan-review coverage lens"

[[prompts]]
id = "plan-review-synth"
file = "prompts/plan-review-synth.md"
description = "plan-review synthesis prompt"

[[prompts]]
id = "design-executability"
file = "prompts/design-executability.md"
description = "design executability lens"

[[prompts]]
id = "design-structure"
file = "prompts/design-structure.md"
description = "design structure lens"

[[prompts]]
id = "design-synth"
file = "prompts/design-synth.md"
description = "design synthesis prompt"

# ── Default code review: one Sol/xhigh pass with post-review risk/cost triage ──
[[workflows]]
id = "code-review"
review = true
[[workflows.nodes]]
id = "review"
agent = "codex"
prompt = "review-sol-risk"
inputs = []

# ── implement-review: the same one-turn Sol/xhigh risk-triaged review ──
[[workflows]]
id = "implement-review"
review = true
[[workflows.nodes]]
id = "review"
agent = "codex"
prompt = "review-sol-risk"
inputs = []

[[workflows]]
id = "spec-review"
review = true
[[workflows.nodes]]
id = "rigor"
agent = "codex"
prompt = "spec-review-rigor"
inputs = []
[[workflows.nodes]]
id = "soundness"
agent = "claude"
prompt = "spec-review-soundness"
inputs = []
[[workflows.nodes]]
id = "synth"
agent = "claude"
prompt = "spec-review-synth"
inputs = ["rigor", "soundness"]

[[workflows]]
id = "plan-review"
review = true
[[workflows.nodes]]
id = "exec"
agent = "codex"
prompt = "plan-review-exec"
inputs = []
[[workflows.nodes]]
id = "coverage"
agent = "claude"
prompt = "plan-review-coverage"
inputs = []
[[workflows.nodes]]
id = "synth"
agent = "claude"
prompt = "plan-review-synth"
inputs = ["exec", "coverage"]

# design: two clean-room architect lenses (firewalled via inputs=[]) + synth.
[[workflows]]
id = "design"
[[workflows.nodes]]
id = "executability"
agent = "codex"
prompt = "design-executability"
inputs = []
[[workflows.nodes]]
id = "structure"
agent = "claude"
prompt = "design-structure"
inputs = []
[[workflows.nodes]]
id = "synth"
agent = "claude"
prompt = "design-synth"
inputs = ["executability", "structure"]
"#;

/// Build the `a2a-bridge.toml` contents for the selected agents.
/// `default` is `--default` if given, else `kiro` if selected, else the first
/// selected agent (so the generated default is always a real entry).
fn build_init_config(
    selected: &[String],
    default_override: Option<&str>,
) -> Result<String, BoxError> {
    let known = known_init_agents();
    let default_agent = match default_override {
        Some(d) => {
            if !selected.iter().any(|a| a == d) {
                return Err(format!("init: --default {d:?} is not among --agents").into());
            }
            d.to_string()
        }
        None if selected.iter().any(|a| a == "kiro") => "kiro".to_string(),
        None => selected[0].clone(),
    };
    let allowed: Vec<String> = selected
        .iter()
        .filter_map(|a| known.iter().find(|(n, _)| n == a).and_then(|(_, c)| *c))
        .map(|c| format!("\"{c}\""))
        .collect();

    let mut out = String::new();
    out.push_str("# Generated by `a2a-bridge init`. See README-a2a-bridge.md.\n");
    out.push_str(&format!("default = \"{default_agent}\"\n\n"));
    out.push_str(&format!(
        "[registry]\nallowed_cmds = [{}]\n\n",
        allowed.join(", ")
    ));
    out.push_str("[store]\npath = \".a2a-bridge/tasks.sqlite\"\nresume_attempt_cap = 3\n\n");
    out.push_str("[server]\naddr = \"127.0.0.1:8080\"\n");
    out.push_str(
        "# Retire an agent's idle shared adapter process (and its MCP children) after N s; 0 = never.\n\
         # adapter_idle_ttl_secs = 300\n",
    );
    for a in selected {
        out.push_str(agent_fragment(a));
    }
    // Workflows reference codex AND claude; emit only when both are present.
    if selected.iter().any(|a| a == "codex") && selected.iter().any(|a| a == "claude") {
        out.push_str(INIT_WORKFLOWS);
    }
    Ok(out)
}

const INIT_USAGE: &str = "\
usage: a2a-bridge init [--dir <path>] [--agents <csv>] [--default <id>] [--force]

Scaffold a working a2a-bridge.toml + prompts/*.md + README-a2a-bridge.md + a .a2a-bridge/ store
dir into --dir (default: .). The ONLY thing that writes an a2a-bridge.toml — `serve`/`mcp`
now hard-error on a missing config instead of auto-writing one.
  --dir <path>    destination directory (default: .)
  --agents <csv>  comma-separated agent ids (default: kiro,codex,claude,api)
                  add antigravity to use an existing agy login over ACP
  --default <id>  override the top-level default agent (must be among --agents)
  --force         overwrite existing managed files (refuses by default)";

/// `a2a-bridge init [--dir <path>] [--agents <csv>] [--default <id>] [--force]`
fn init_cmd(args: &[String]) -> Result<(), BoxError> {
    let dir = PathBuf::from(flag(args, "--dir").unwrap_or("."));
    let agents_csv = flag(args, "--agents")
        .unwrap_or("kiro,codex,claude,api")
        .to_string();
    let default_override = flag(args, "--default");
    let force = args.iter().any(|a| a == "--force");

    let known = known_init_agents();
    let selected: Vec<String> = agents_csv
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if selected.is_empty() {
        return Err("init: --agents must list at least one agent".into());
    }
    for a in &selected {
        if !known.iter().any(|(n, _)| n == a) {
            return Err(format!(
                "init: unknown agent {a:?} (known: kiro, codex, claude, api, antigravity)"
            )
            .into());
        }
    }

    let config = build_init_config(&selected, default_override)?;

    // Assemble the managed file set: config + README + the 9 prompts.
    let mut files: Vec<(PathBuf, String)> = vec![
        (dir.join("a2a-bridge.toml"), config),
        (dir.join("README-a2a-bridge.md"), INIT_README.to_string()),
    ];
    for (rel, contents) in INIT_PROMPTS {
        files.push((dir.join(rel), contents.to_string()));
    }

    // Clobber guard: refuse if any managed file exists, unless --force.
    if !force {
        let existing: Vec<String> = files
            .iter()
            .filter(|(p, _)| p.exists())
            .map(|(p, _)| p.display().to_string())
            .collect();
        if !existing.is_empty() {
            return Err(format!(
                "init: refusing to overwrite existing files (use --force):\n  {}",
                existing.join("\n  ")
            )
            .into());
        }
    }

    // Write everything (creating parent dirs); never touch unknown files.
    std::fs::create_dir_all(dir.join("prompts"))?;
    std::fs::create_dir_all(dir.join(".a2a-bridge"))?;
    for (path, contents) in &files {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, contents)?;
    }

    println!(
        "Initialized a2a-bridge config in {} ({} agent{}: {}).",
        dir.display(),
        selected.len(),
        if selected.len() == 1 { "" } else { "s" },
        selected.join(", ")
    );
    let cfg_path = dir.join("a2a-bridge.toml").display().to_string();
    println!("Serve:         a2a-bridge serve --config {cfg_path}");
    println!(
        "Run a workflow: a2a-bridge run-workflow code-review --input <file> --session-cwd <repo> --config {cfg_path}"
    );
    println!(
        "More:          a2a-bridge help  (and `a2a-bridge <subcommand> --help`); quickstart in AGENTS.md"
    );
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OperatorContainerAuthorityV1 {
    runtime: String,
    identity: bridge_core::reaper::ContainerRuntimeIdentityV1,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum OperatorIdentityObservationV1 {
    Found(bridge_core::reaper::ContainerRuntimeIdentityV1),
    Absent,
    Unknown,
}

fn operator_observe_container_identity(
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

fn select_operator_container_authority(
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

fn operator_identity_matches(
    authority: &OperatorContainerAuthorityV1,
    current: &bridge_core::reaper::ContainerRuntimeIdentityV1,
) -> bool {
    current == &authority.identity
}

fn discover_operator_container_authority(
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

fn operator_remove_container(authority: &OperatorContainerAuthorityV1) -> bool {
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
fn containers_cmd(args: &[String]) -> Result<(), BoxError> {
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

/// Execute `a2a-bridge storage report` — the STRICTLY READ-ONLY audit instrument the storage reapers
/// (custody plan §3 S3/S4) are gated on. It deletes nothing, pushes nothing, fetches nothing, and mutates
/// no state.
///
/// It deliberately does NOT call `recover_orphans` or any worktree sweep, unlike `implement`/`merge`/
/// `serve`: those entry points reap crash-orphans before their first use, which would make a "read-only"
/// report a mutating command. `containers_cmd` is the precedent — an operator surface that loads config
/// and probes, without booting the run machinery. It also resolves `[worktrees]` via
/// `worktree_runtime_parts` rather than `resolve_worktree_runtime_cfg`, because the latter
/// `create_dir_all`s the worktree root.
///
/// Pure / FS-only cores live in the `storage_report` module; this orchestrates the config load, the
/// best-effort container-runtime shell-out, and printing. Synchronous (no async I/O).
fn storage_cmd(args: &[String]) -> Result<(), BoxError> {
    use storage_report as sr;

    // The subcommand is REQUIRED, not defaulted: `storage` now carries a DESTRUCTIVE verb, and a bare
    // `a2a-bridge storage` that silently meant one would be a footgun.
    let has_sub = args.first().map(|a| !a.starts_with("--")).unwrap_or(false);
    // Dispatch BEFORE the help check, not after: `storage reap --help` must reach the DESTRUCTIVE
    // command's own gate documentation (and `--clones --help` its class's), not the umbrella page.
    // Checking `--help` first here made both unreachable.
    if has_sub && args[0] == "reap" {
        if args[1..].iter().any(|a| a == "--verify-cache") {
            return storage_verify_cache::command(&args[1..]);
        }
        return storage_reap_cmd(&args[1..]);
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", sr::STORAGE_USAGE);
        return Ok(());
    }
    let Some(sub) = has_sub.then(|| args[0].as_str()) else {
        return Err(format!(
            "storage: needs an action (expected: report | reap)\n{}",
            sr::STORAGE_USAGE
        )
        .into());
    };
    if sub != "report" {
        return Err(format!(
            "storage: unknown action {sub:?} (expected: report | reap)\n{}",
            sr::STORAGE_USAGE
        )
        .into());
    }

    let mut config: Option<PathBuf> = None;
    let mut json = false;
    let mut it = args.iter();
    it.next(); // consume the subcommand positional
    while let Some(f) = it.next() {
        match f.as_str() {
            "--config" => {
                config = Some(PathBuf::from(
                    it.next().ok_or("storage: --config needs a value")?,
                ))
            }
            "--json" => json = true,
            other => {
                return Err(
                    format!("storage: unknown flag {other:?}\n{}", sr::STORAGE_USAGE).into(),
                );
            }
        }
    }

    let config_path = require_config_path(config)?;
    let raw = std::fs::read_to_string(&config_path)
        .map_err(|e| format!("storage: read config {config_path:?}: {e}"))?;
    let cfg =
        config::RegistryConfig::parse(&raw).map_err(|e| format!("storage: config parse: {e}"))?;

    let mut notes: Vec<String> = Vec::new();
    let mut roots: Vec<String> = Vec::new();
    let mut items: Vec<sr::ReportItem> = Vec::new();

    // Root 1: `<allowed_cwd_root>/.a2a-implement`, resolved exactly as `implement_cmd` does
    // (canonicalized allowed_cwd_root + `.a2a-implement`) — but never created.
    let mut primary: Option<PathBuf> = None;
    match cfg.allowed_cwd_root.as_deref() {
        None => notes.push(
            "config has no allowed_cwd_root — no implement root to scan (the same field \
             `a2a-bridge implement` requires)"
                .into(),
        ),
        Some(root) => match std::fs::canonicalize(root) {
            Err(e) => notes.push(format!("allowed_cwd_root {root:?} is not resolvable: {e}")),
            Ok(canon) => {
                let impl_dir = canon.join(".a2a-implement");
                // `verify_root` (not `is_dir`, which follows symlinks): a symlinked `.a2a-implement`
                // would redirect the entire scan onto whatever it points at, and every path enumerated
                // through it would be reported as bridge-owned.
                match sr::verify_root(&impl_dir) {
                    Ok(verified) => {
                        roots.push(sr::display_path(&verified));
                        items.extend(sr::scan_implement_root(&verified, &mut notes));
                        primary = Some(verified);
                    }
                    Err(e) if impl_dir.exists() => {
                        notes.push(format!("implement root NOT scanned: {e}"));
                        primary = Some(canon);
                    }
                    Err(_) => {
                        notes.push(format!(
                            "no implement root at {} (nothing has been cloned yet)",
                            impl_dir.display()
                        ));
                        primary = Some(canon);
                    }
                }
            }
        },
    }

    // Root 2: `[worktrees].root`, when enabled. `worktree_runtime_parts` validates + resolves it WITHOUT
    // the `create_dir_all` that `resolve_worktree_runtime_cfg` performs.
    match worktree_runtime_parts(&cfg) {
        Err(e) => notes.push(format!("[worktrees] not scanned: {e}")),
        Ok(None) => {}
        Ok(Some((root, _allowed))) => {
            let path = PathBuf::from(&root);
            match sr::verify_root(&path) {
                Ok(verified) => {
                    roots.push(sr::display_path(&verified));
                    items.extend(sr::scan_worktree_root(&verified, &mut notes));
                }
                Err(e) if path.exists() => {
                    notes.push(format!("[worktrees] root NOT scanned: {e}"));
                }
                Err(_) => notes.push(format!("[worktrees] root {root} does not exist yet")),
            }
        }
    }

    // Best-effort container-runtime pass: bridge-labeled volumes, plus the mount/lease evidence carried
    // by managed containers. An unreachable runtime is a NOTE, never a failure.
    let _runtimes = storage_runtime_pass(&raw, &config_path, &mut items, &mut notes);

    let verify_caches = match storage_verify_cache::collect(&raw, &docker_runner, false) {
        Ok(rows) => rows,
        Err(e) => {
            notes.push(format!("verify-cache measurements unavailable: {e}"));
            Vec::new()
        }
    };
    for usage in &verify_caches {
        let existing = items.iter().position(|item| {
            item.path == usage.volume
                && item
                    .note
                    .as_ref()
                    .is_some_and(|n| n.starts_with(&format!("{} volume", usage.runtime)))
        });
        let index = existing.unwrap_or_else(|| {
            items.push(sr::ReportItem {
                path: usage.volume.clone(),
                source: sr::ItemSource::VolumeName,
                class: sr::PayloadClass::DependencyCache,
                checkout_kind: None,
                run_id: None,
                measured: sr::Measured::default(),
                consumers: sr::LiveConsumers::default(),
                git: None,
                note: None,
            });
            items.len() - 1
        });
        let item = &mut items[index];
        item.measured.logical_bytes = usage.logical_bytes;
        item.measured.disk_bytes = usage.disk_bytes;
        item.measured.errors = u64::from(usage.error.is_some());
        item.note = Some(usage.note());
        notes.push(usage.note());
    }
    items.sort_by(|a, b| {
        (a.class, a.checkout_kind, &a.path).cmp(&(b.class, b.checkout_kind, &b.path))
    });
    let totals = sr::totals(&items);
    let probe_coverage = sr::probe_coverage(&items);
    let volume_path = primary
        .clone()
        .or_else(|| config_path.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    let (free_bytes, total_bytes) = sr::filesystem_space(&volume_path);
    let report = sr::StorageReport {
        roots,
        items,
        totals,
        probe_coverage,
        data_volume: sr::DataVolume {
            path: sr::display_path(&volume_path),
            free_bytes,
            total_bytes,
        },
        notes,
    };

    if json {
        let mut value = serde_json::to_value(&report)?;
        value["verify_caches"] = serde_json::to_value(&verify_caches)?;
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        print!("{}", sr::render_text(&report));
    }
    Ok(())
}

/// Best-effort read-only container-runtime pass for `storage report`: list bridge-labeled volumes, and
/// mark any scanned path that a managed container currently mounts (with that container's lease
/// liveness). Every failure degrades to `unknown` + a note — the report must never fail because Docker
/// is down. Only `volume ls` / `ps` are ever run; nothing is created or removed.
/// Returns how many container runtimes this config declares — the reaper needs that count to decide
/// whether an unanswered container axis is a blind spot (runtimes configured) or simply out of scope.
fn storage_runtime_pass(
    raw_config: &str,
    config_path: &Path,
    items: &mut Vec<storage_report::ReportItem>,
    notes: &mut Vec<String>,
) -> usize {
    use storage_report as sr;

    // Re-parsed rather than threaded in: `into_snapshot` consumes the config, and the caller still needs
    // it for `[worktrees]` resolution.
    let Ok(snapshot) = config::RegistryConfig::parse(raw_config).and_then(|c| c.into_snapshot())
    else {
        notes.push("config snapshot unavailable — container volumes not listed".into());
        // Zero runtimes KNOWN, not zero runtimes configured: the caller must treat an unparseable
        // config as an uncovered container axis, never as "there are no containers".
        return 0;
    };
    let owner_config_path =
        std::fs::canonicalize(config_path).unwrap_or_else(|_| config_path.to_path_buf());
    // Best-effort [verify] runtime inclusion (F-1 item 1), mirroring `containers_cmd`'s scan.
    let verify_runtime = config::RegistryConfig::parse(raw_config)
        .ok()
        .and_then(|c| {
            c.verify.map(|v| {
                v.runtime
                    .unwrap_or_else(|| bridge_core::domain::DEFAULT_RUNTIME.to_string())
            })
        });
    let runtimes = {
        let r = run_guard_runtimes(&snapshot, &owner_config_path, verify_runtime.as_deref());
        if r.is_empty() {
            vec!["docker".to_string()]
        } else {
            r
        }
    };

    // 1. Managed containers: `a2a.repo` names a mounted path, `a2a.lease` its liveness handle.
    let my_host = bridge_core::liveness::host_id();
    let probe = bridge_core::liveness::FsLeaseProbe;
    let mut evidence = sr::MountEvidence {
        runtimes_configured: runtimes.len(),
        ..Default::default()
    };
    let mut ps_answered = false;
    // One `ps` line → (canonical repo path, that container's lease liveness). `None` = unparseable,
    // which `ps_outcome` treats as "this runtime's answer is incomplete", NOT as a skippable line.
    let parse_line = |line: &str| -> Option<(String, sr::HolderState)> {
        let rec = containers::parse_record(line)?;
        if rec.repo.is_empty() {
            return None;
        }
        let labels = std::collections::HashMap::from([
            ("a2a.host".to_string(), rec.host.clone()),
            ("a2a.lease".to_string(), rec.lease.clone()),
        ]);
        let lease = match bridge_core::run_identity::classify(&labels, &my_host, &probe) {
            bridge_core::run_identity::Verdict::Alive => sr::HolderState::Held,
            bridge_core::run_identity::Verdict::Dead => sr::HolderState::Free,
            bridge_core::run_identity::Verdict::Unknown => sr::HolderState::Unknown,
        };
        Some((sr::display_path(Path::new(&rec.repo)), lease))
    };
    for runtime in &runtimes {
        let stdout =
            bridge_core::control_command::output(std::process::Command::new(runtime).args([
                "ps",
                "--filter",
                "label=a2a.managed=1",
                "--format",
                containers::LIST_FORMAT,
            ]))
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned());
        let outcome = sr::ps_outcome(runtime, stdout.as_deref(), parse_line, notes);
        if !outcome.answered {
            continue;
        }
        ps_answered = true;
        evidence.runtimes_answered += 1;
        for (key, lease) in outcome.records {
            // Two runtimes can both report the same repo; merge conservatively rather than let the
            // last writer win.
            let merged = match evidence.by_repo.get(&key) {
                Some(prev) => sr::merge_holder(*prev, lease),
                None => lease,
            };
            evidence.by_repo.insert(key, merged);
        }
    }
    // Mount evidence and lease evidence are recorded INDEPENDENTLY. `resolve_mount` owns the judgement:
    // it refuses to report `Free` unless every configured runtime answered AND the item's path is even
    // representable in an `a2a.repo` label (the label sanitizer strips non-ASCII and caps at 200 chars,
    // so a unicode or very long path can never match).
    for it in items.iter_mut() {
        let (mount, lease) = sr::resolve_mount(&it.path, &evidence);
        it.consumers.container_mount = mount;
        // Never downgrade evidence a scan already established (e.g. a worktree sidecar's lease).
        if let Some(lease) = lease {
            if it.consumers.run_lease == sr::HolderState::Unknown {
                it.consumers.run_lease = lease;
            }
        }
    }

    // 2. Bridge-labeled volumes. Sizes need `system df -v`, which is expensive and often unavailable, so
    //    they are reported `unknown` rather than paid for on every audit.
    let mut volumes_answered = false;
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for runtime in &runtimes {
        let Ok(out) =
            bridge_core::control_command::output(std::process::Command::new(runtime).args([
                "volume",
                "ls",
                "--format",
                "{{.Name}}",
            ]))
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        volumes_answered = true;
        for name in String::from_utf8_lossy(&out.stdout).lines() {
            let name = name.trim();
            let Some(class) = sr::classify_volume(name) else {
                continue;
            };
            if !seen.insert(format!("{runtime}:{name}")) {
                continue;
            }
            items.push(sr::ReportItem {
                path: name.to_string(),
                // Declared, not inferred: this row's `path` is a volume NAME. Destructive code reads
                // this field rather than deducing "not a path" from the string's shape.
                source: sr::ItemSource::VolumeName,
                class,
                checkout_kind: None,
                run_id: None,
                measured: sr::Measured::default(),
                consumers: sr::LiveConsumers::default(),
                git: None,
                note: Some(format!("{runtime} volume; size not measured")),
            });
        }
    }
    // The two queries fail independently — `ps` can answer while `volume ls` is denied, and vice versa.
    // One note for both would claim more (or less) than was observed. (Per-runtime `ps` failures are
    // already noted by `ps_outcome`, which names the runtime; this is the nothing-answered summary.)
    if !ps_answered && !runtimes.is_empty() {
        notes.push(
            "no container runtime produced a complete `ps` answer — container-mount consumers are \
             unknown for every item"
                .into(),
        );
    }
    if !volumes_answered {
        notes.push(
            "container runtime did not answer `volume ls` — bridge-labeled volumes are not listed"
                .into(),
        );
    }
    runtimes.len()
}

/// The production [`storage_reap::ReapEnv`]: the real ADR-0025 operation flock, a real `lsof` probe,
/// real `statvfs`, and a real recursive removal. Every one of these is behind the seam so the
/// orchestration in `storage_reap` is testable without a host — the S2 fold review's carried demand.
struct HostReapEnv;

impl storage_reap::ReapEnv for HostReapEnv {
    type Lock = bridge_core::liveness::PersistentLockGuard;

    /// The SAME lock `implement_resume::acquire_operation_lock` and `merge` take: the namespace is
    /// `<implement root>/.operation-locks/` and the id is the run directory's name. Reusing the exact
    /// path is the point — a reaper holding a lock nobody else contends for gates nothing.
    fn acquire_operation_lock(
        &self,
        implement_root: &Path,
        run_id: &str,
    ) -> Result<Self::Lock, storage_reap::LockFailure> {
        if run_id.is_empty() || run_id.contains('/') || run_id == "." || run_id == ".." {
            return Err(storage_reap::LockFailure::Unavailable(format!(
                "run id {run_id:?} is not a single path component"
            )));
        }
        let dir = implement_root.join(storage_report::OPERATION_LOCK_DIR);
        bridge_core::liveness::acquire_persistent_lock_in(&dir, run_id).map_err(|e| {
            if e.kind() == std::io::ErrorKind::WouldBlock {
                storage_reap::LockFailure::Contended
            } else {
                storage_reap::LockFailure::Unavailable(e.to_string())
            }
        })
    }

    /// `lsof -w -t +D <path>`: `+D` descends the tree and reports cwd, open-file and mmap holders;
    /// `-t` prints pids only; `-w` suppresses advisory warnings so a NONEMPTY stderr means a genuine
    /// failure rather than noise. The verdict itself is [`storage_reap::lsof_outcome`]'s — a pure
    /// parser that never reads the exit status, because `lsof` exits 1 for "found nothing" AND for a
    /// real error.
    fn probe_consumers(&self, path: &Path) -> storage_reap::ConsumerProbe {
        match std::process::Command::new("lsof")
            .args(["-w", "-t", "+D"])
            .arg(path)
            .output()
        {
            Err(_) => storage_reap::lsof_outcome(storage_reap::LsofStatus::NotSpawned, "", ""),
            Ok(o) => {
                // `Ok` only means the child was reaped, not that it ran to completion: a signalled
                // `lsof` yields `code() == None`, and its empty output must never read as "idle".
                let status = match o.status.code() {
                    Some(c) => storage_reap::LsofStatus::Exited(c),
                    None => storage_reap::LsofStatus::Signaled(signal_of(&o.status)),
                };
                storage_reap::lsof_outcome(
                    status,
                    &String::from_utf8_lossy(&o.stdout),
                    &String::from_utf8_lossy(&o.stderr),
                )
            }
        }
    }

    /// `kill(pid, 0)`: `Ok` ⇒ alive, `EPERM` ⇒ alive (a process we may not signal is still running),
    /// `ESRCH` ⇒ dead. Any other errno is UNKNOWN, which parks rather than guessing.
    fn process_alive(&self, pid: u32) -> storage_reap::PidLiveness {
        // SAFETY: `kill` with signal 0 performs the permission/existence check only; it delivers
        // nothing and cannot affect the target.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return storage_reap::PidLiveness::Alive;
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::EPERM) => storage_reap::PidLiveness::Alive,
            Some(libc::ESRCH) => storage_reap::PidLiveness::Dead,
            other => storage_reap::PidLiveness::Unknown(format!(
                "kill({pid}, 0) failed with errno {other:?}"
            )),
        }
    }

    fn free_bytes(&self, path: &Path) -> Option<u64> {
        storage_report::filesystem_space(path).0
    }

    fn remove_tree(&self, path: &Path) -> Result<(), String> {
        std::fs::remove_dir_all(path).map_err(|e| e.to_string())
    }

    fn now_epoch_secs(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    fn write_intent(&self, evidence_dir: &Path, json: &str) -> Result<String, String> {
        self.write_durable(evidence_dir, "storage-reap-intent", json)
    }

    fn write_receipt(&self, evidence_dir: &Path, json: &str) -> Result<String, String> {
        self.write_durable(evidence_dir, "storage-reap", json)
    }

    /// The fold receipt: a STABLE name in a namespace that outlives the clone, written twice (intent,
    /// then outcome). Published by rename so the second write cannot leave a torn file where the first
    /// one's durable record used to be, and fsync'd on both the file and its parent directory.
    fn write_named(&self, dir: &Path, file_name: &str, json: &str) -> Result<String, String> {
        use std::io::Write as _;
        if file_name.is_empty() || file_name.contains('/') || file_name.starts_with('.') {
            return Err(format!("refusing to write receipt name {file_name:?}"));
        }
        std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
        let path = dir.join(file_name);
        let tmp = dir.join(format!("{file_name}.{}.tmp", std::process::id()));
        let mut f =
            std::fs::File::create(&tmp).map_err(|e| format!("create {}: {e}", tmp.display()))?;
        f.write_all(json.as_bytes())
            .map_err(|e| format!("write {}: {e}", tmp.display()))?;
        f.sync_all()
            .map_err(|e| format!("fsync {}: {e}", tmp.display()))?;
        drop(f);
        std::fs::rename(&tmp, &path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("publish {}: {e}", path.display())
        })?;
        // Directory barrier: publishes the entry itself. PROPAGATED — a receipt whose directory
        // entry never reached the disk is not a durable receipt, and swallowing this made the fold
        // receipt's crash-durability claim unfalsifiable.
        self.sync_dir_path(dir)?;
        Ok(path.to_string_lossy().into_owned())
    }

    /// Copy this run's Evidence out of a clone about to be deleted. `sources` mixes the sidecar
    /// DIRECTORY (recursed) with the `.git`-scoped evidence FILES that sit beside it.
    ///
    /// Nothing here is ever skipped and nothing is ever followed: a symlink, FIFO, socket or device is
    /// an ERROR, because the two silent alternatives are both wrong — following one copies whatever a
    /// `:rw` container aimed it at and files it as this run's evidence, while skipping one deletes the
    /// clone with "evidence preserved" on the receipt. (The caller's structural preflight refuses these
    /// shapes before anything is copied; this is the same rule enforced at the moment of the write, in
    /// case the tree changed underneath.)
    ///
    /// EVERY durability barrier is propagated: each copied file is fsync'd and each directory it lands
    /// in is fsync'd, and a failure of either fails the copy. An unsynced copy of a record whose
    /// original is about to be unlinked is not a preserved record.
    fn copy_evidence(&self, sources: &[PathBuf], to: &Path) -> Result<Vec<String>, String> {
        let mut copied = Vec::new();
        for src in sources {
            let md = match std::fs::symlink_metadata(src) {
                Ok(md) => md,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("stat {}: {e}", src.display())),
            };
            if md.file_type().is_symlink() {
                return Err(format!(
                    "{} is a symlink — never followed, never skipped",
                    src.display()
                ));
            }
            if md.is_file() {
                let name = src
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or_else(|| format!("{} has no usable name", src.to_string_lossy()))?
                    .to_string();
                self.copy_one(src, to, &name)?;
                copied.push(name);
                continue;
            }
            if !md.is_dir() {
                return Err(format!(
                    "{} is neither a regular file nor a directory",
                    src.display()
                ));
            }
            copied.extend(self.copy_dir(src, to)?);
        }
        if !copied.is_empty() {
            self.sync_dir_path(to)?;
        }
        Ok(copied)
    }

    /// Fsync a directory, propagating both the open and the sync failure. Called on the receipt
    /// namespace and its parent before the first removal.
    fn sync_dir(&self, dir: &Path) -> Result<(), String> {
        self.sync_dir_path(dir)
    }

    fn progress(&self, message: &str) {
        eprintln!("storage reap: {message}");
    }
}

impl HostReapEnv {
    /// One evidence file, copied and made durable. Both barriers are propagated: a copy that returned
    /// success without reaching the disk is exactly the failure this whole path exists to prevent.
    fn copy_one(&self, src: &Path, dir: &Path, name: &str) -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
        let dst = dir.join(name);
        std::fs::copy(src, &dst)
            .map_err(|e| format!("copy {} -> {}: {e}", src.display(), dst.display()))?;
        let f = std::fs::File::open(&dst)
            .map_err(|e| format!("reopen {} for fsync: {e}", dst.display()))?;
        f.sync_all()
            .map_err(|e| format!("fsync {}: {e}", dst.display()))
    }

    /// Recursive half of [`HostReapEnv::copy_evidence`], with the same refuse-never-skip rule.
    fn copy_dir(&self, from: &Path, to: &Path) -> Result<Vec<String>, String> {
        let mut copied = Vec::new();
        let entries =
            std::fs::read_dir(from).map_err(|e| format!("read {}: {e}", from.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("read {}: {e}", from.display()))?;
            let src = entry.path();
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                return Err(format!(
                    "evidence entry {} has a non-UTF-8 name — refusing to preserve it under a \
                     guessed name",
                    src.to_string_lossy()
                ));
            };
            let md = std::fs::symlink_metadata(&src)
                .map_err(|e| format!("stat {}: {e}", src.display()))?;
            if md.file_type().is_symlink() {
                return Err(format!(
                    "{} is a symlink — never followed, never skipped",
                    src.display()
                ));
            }
            if md.is_dir() {
                let nested = self.copy_dir(&src, &to.join(&name))?;
                copied.extend(nested.into_iter().map(|n| format!("{name}/{n}")));
                continue;
            }
            if !md.is_file() {
                return Err(format!(
                    "{} is neither a regular file nor a directory (FIFO, socket or device) — it \
                     cannot be preserved, and skipping it would delete the clone while claiming it \
                     was",
                    src.display()
                ));
            }
            self.copy_one(&src, to, &name)?;
            copied.push(name);
        }
        if !copied.is_empty() {
            self.sync_dir_path(to)?;
        }
        Ok(copied)
    }

    /// Open + fsync a directory, propagating BOTH failures. A silently-swallowed directory barrier is
    /// the difference between a receipt that survives a crash and one that never existed.
    fn sync_dir_path(&self, dir: &Path) -> Result<(), String> {
        let d = std::fs::File::open(dir).map_err(|e| format!("open {}: {e}", dir.display()))?;
        d.sync_all()
            .map_err(|e| format!("fsync {}: {e}", dir.display()))
    }

    /// Write + FSYNC an evidence file, then fsync its parent directory. Both barriers matter for the
    /// intent record: an unsynced file can survive a crash as a zero-length entry, and an unsynced
    /// parent can lose the directory entry entirely — either way the record we crashed to preserve
    /// would not be there.
    fn write_durable(&self, dir: &Path, stem: &str, json: &str) -> Result<String, String> {
        use std::io::Write as _;
        std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
        let name = format!(
            "{stem}-{}-{}.json",
            storage_reap::ReapEnv::now_epoch_secs(self),
            std::process::id()
        );
        let path = dir.join(name);
        let mut f =
            std::fs::File::create(&path).map_err(|e| format!("create {}: {e}", path.display()))?;
        f.write_all(json.as_bytes())
            .map_err(|e| format!("write {}: {e}", path.display()))?;
        f.sync_all()
            .map_err(|e| format!("fsync {}: {e}", path.display()))?;
        drop(f);
        // Directory barrier: publishes the entry itself.
        // Directory barrier: publishes the entry itself. PROPAGATED — a receipt whose directory
        // entry never reached the disk is not a durable receipt, and swallowing this made the fold
        // receipt's crash-durability claim unfalsifiable.
        self.sync_dir_path(dir)?;
        Ok(path.to_string_lossy().into_owned())
    }
}

/// The signal number that terminated a child, for the `lsof` admissibility check.
#[cfg(unix)]
fn signal_of(status: &std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt as _;
    status.signal().unwrap_or(0)
}

#[cfg(not(unix))]
fn signal_of(_status: &std::process::ExitStatus) -> i32 {
    0
}

/// Execute `a2a-bridge storage reap --build-targets [--dry-run]` — the FIRST destructive authority in
/// the storage system (custody plan §3 S3).
///
/// It scans ONLY `<allowed_cwd_root>/.a2a-implement`, because that is the root whose runs have an
/// operation lock to hold across the destructive boundary. `[worktrees]` payloads are deliberately not
/// enumerated here: their custody handle is the ADR-0025 sidecar lease, not the operation lock, and
/// inventing a boundary for them would be a different gate — recorded for S4 rather than guessed at.
fn storage_reap_cmd(args: &[String]) -> Result<(), BoxError> {
    use storage_reap as rp;
    use storage_reap_clones as rc;
    use storage_report as sr;

    let wants_clones = args.iter().any(|a| a == "--clones");
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "{}",
            if wants_clones {
                rc::CLONES_USAGE
            } else {
                rp::REAP_USAGE
            }
        );
        return Ok(());
    }
    let mut config: Option<PathBuf> = None;
    let mut json = false;
    let mut dry_run = false;
    let mut build_targets = false;
    let mut clones = false;
    let mut disposition_list: Option<PathBuf> = None;
    let mut it = args.iter();
    while let Some(f) = it.next() {
        match f.as_str() {
            "--config" => {
                config = Some(PathBuf::from(
                    it.next().ok_or("storage reap: --config needs a value")?,
                ))
            }
            "--json" => json = true,
            "--dry-run" => dry_run = true,
            "--build-targets" => build_targets = true,
            "--clones" => clones = true,
            "--disposition-list" => {
                disposition_list = Some(PathBuf::from(
                    it.next()
                        .ok_or("storage reap: --disposition-list needs a <path>")?,
                ))
            }
            other => {
                return Err(
                    format!("storage reap: unknown flag {other:?}\n{}", rp::REAP_USAGE).into(),
                );
            }
        }
    }
    // The disposition license belongs to ONE authority. `--build-targets` has no content-on-main gate
    // for a license to replace, so a list handed to it would be silently inert — and an operator who
    // believed a deletion was authorized when nothing read the authorization is exactly the state this
    // refuses. Checked before the class rules so the message names the real mistake.
    if disposition_list.is_some() && !clones {
        return Err(format!(
            "storage reap: --disposition-list applies only to `--clones` (it replaces that \
             authority's content-on-main gate; `--build-targets` has no such gate for it to \
             replace)\n{}",
            rc::CLONES_USAGE
        )
        .into());
    }
    // No default payload class. `storage reap` with no class named is refused rather than interpreted:
    // this command deletes, and an operator who did not say what must not have it inferred.
    if !build_targets && !clones {
        return Err(format!(
            "storage reap: refusing to run without --build-targets or --clones (there is no default \
             payload class for a destructive command)\n{}",
            rp::REAP_USAGE
        )
        .into());
    }
    // Two DIFFERENT destructive authorities with different gates and different receipts. Running them
    // in one invocation would also invert the plan's §6 reclaim order in a single output the operator
    // cannot audit class by class.
    if build_targets && clones {
        return Err(format!(
            "storage reap: --build-targets and --clones are separate authorities with different \
             gates and different receipts; run them one at a time (targets first — §6 reclaim \
             order)\n{}",
            rp::REAP_USAGE
        )
        .into());
    }

    // The license is loaded, validated and HASHED before anything is scanned. A malformed one is a
    // command failure, never a warning: an owner who wrote a list and saw the command proceed would
    // reasonably read the result as "the runs I authorized were considered".
    let disposition = match &disposition_list {
        Some(p) => Some(
            rc::load_disposition_list(p)
                .map_err(|e| format!("storage reap: --disposition-list: {e}"))?,
        ),
        None => None,
    };

    let config_path = require_config_path(config)?;
    let raw = std::fs::read_to_string(&config_path)
        .map_err(|e| format!("storage reap: read config {config_path:?}: {e}"))?;
    let cfg = config::RegistryConfig::parse(&raw)
        .map_err(|e| format!("storage reap: config parse: {e}"))?;

    let mut notes: Vec<String> = Vec::new();
    // D-2 roots are resolved BEFORE the scan: a root we cannot identify refuses the whole command.
    let protected = rp::ProtectedRoots::resolve(&cfg.storage.protected_roots, &mut notes)
        .map_err(|e| format!("storage reap: {e}"))?;
    if protected.is_empty() {
        // Disclosed rather than assumed benign: containment inside the pinned scan root is still
        // enforced, but no D-2 root is declared, so the operator's own list is doing no work here.
        notes.push(
            "no `[storage].protected_roots` are configured — the D-2 refusal has nothing to match, \
             and only the pinned-scan-root containment gate is limiting this reap's blast radius"
                .into(),
        );
    }

    let root = cfg
        .allowed_cwd_root
        .as_deref()
        .ok_or("storage reap: config needs allowed_cwd_root (the implement root's anchor)")?;
    let canon = std::fs::canonicalize(root)
        .map_err(|e| format!("storage reap: allowed_cwd_root {root:?}: {e}"))?;
    let impl_dir = canon.join(".a2a-implement");
    let verified = sr::verify_root(&impl_dir).map_err(|e| format!("storage reap: {e}"))?;

    let mut items = sr::scan_implement_root(&verified, &mut notes);
    // The container pass is a GATE INPUT, not decoration: a container that mounts a payload is a live
    // consumer, and `resolve_mount` refuses to answer `free` unless every configured runtime answered.
    let runtimes_configured = storage_runtime_pass(&raw, &config_path, &mut items, &mut notes);

    let mut report = if clones {
        storage_reap_clones::reap_clones(
            storage_reap_clones::ClonesRequest {
                scan_root: &verified,
                items: &items,
                protected: &protected,
                dry_run,
                runtimes_configured,
                lookback: cfg.storage.clone_reap_lookback,
                disposition: disposition.as_ref(),
            },
            &HostReapEnv,
        )
    } else {
        rp::reap_build_targets(
            rp::ReapRequest {
                scan_root: &verified,
                items: &items,
                protected: &protected,
                dry_run,
                runtimes_configured,
            },
            &HostReapEnv,
        )
    };
    report.notes.splice(0..0, notes);
    report.notes.push(
        "scope: this reap covers the `.a2a-implement` root only. `[worktrees]` payloads are not \
         enumerated here — a worktree's custody handle is the ADR-0025 sidecar lease, and neither \
         of this command's run-idleness gates (the `impl-<pid>-<nonce>` owner probe and the per-run \
         operation lock) applies to one."
            .into(),
    );
    if clones {
        report.notes.push(format!(
            "containment window: `[storage] clone_reap_lookback` = {} commits of source main. A \
             search that runs out of history answers `unknown`, which PARKS the clone — raising this \
             finds more landings, it never licenses a deletion the gate would otherwise refuse.",
            cfg.storage.clone_reap_lookback
        ));
        report.notes.push(format!(
            "fold receipts live in `{}/{}` — a SIBLING of the clones, so they outlive the runs they \
             describe (plan §7). Payload archives are separate: `[evidence]` selects their storage \
             location and retention policy.",
            sr::display_path(&verified),
            sr::RECEIPTS_DIR
        ));
    }
    if runtimes_configured == 0 {
        report.notes.push(
            "container axis NOT COVERED: no container runtime is configured, so no container was \
             asked whether it mounts these payloads. The host open-file probe runs on the host \
             kernel and cannot see inside a container VM."
                .into(),
        );
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if clones {
        print!("{}", storage_reap_clones::render_text(&report));
    } else {
        print!("{}", rp::render_text(&report));
    }
    // A reap whose record was lost is not a successful reap. Reducing this to a printed note would
    // let an automated caller read a zero exit status as "reaped and recorded".
    if !report.receipt_failures.is_empty() {
        return Err(format!(
            "storage reap: payloads were removed but {} receipt(s) could not be written — the \
             durable record of this reap is incomplete: {}",
            report.receipt_failures.len(),
            report.receipt_failures.join("; ")
        )
        .into());
    }
    Ok(())
}

async fn mcp_cmd(args: &[String]) -> Result<(), BoxError> {
    bridge_observ::init_stderr();

    let mut explicit_config: Option<PathBuf> = None;
    let mut store_override: Option<PathBuf> = None;
    let mut examples_policy = None;
    let mut project_markers = Vec::new();
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        match a.as_str() {
            "--help" | "-h" => {
                println!("{MCP_USAGE}");
                return Ok(());
            }
            "--config" => {
                explicit_config = Some(PathBuf::from(
                    iter.next().ok_or("mcp: --config requires a <path>")?,
                ));
            }
            "--store" => {
                store_override = Some(PathBuf::from(
                    iter.next().ok_or("mcp: --store requires a <path>")?,
                ));
            }
            "--examples-policy" => {
                examples_policy = Some(ExamplesPolicy::parse(
                    iter.next()
                        .ok_or("mcp: --examples-policy requires off|warn|deny")?,
                )?);
            }
            "--project-marker" => {
                project_markers.push(
                    iter.next()
                        .ok_or("mcp: --project-marker requires a value")?
                        .to_string(),
                );
            }
            other => {
                return Err(format!("mcp: unknown flag {other:?}\n{MCP_USAGE}").into());
            }
        }
    }

    let call_depth = match std::env::var(bridge_core::mcp::MANAGED_MCP_CALL_DEPTH_ENV) {
        Ok(raw) => raw.parse::<u32>().map_err(|_| {
            format!(
                "a2a-bridge mcp: invalid {} value; expected a non-negative integer",
                bridge_core::mcp::MANAGED_MCP_CALL_DEPTH_ENV
            )
        })?,
        Err(std::env::VarError::NotPresent) => 0,
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(format!(
                "a2a-bridge mcp: invalid non-Unicode {} value",
                bridge_core::mcp::MANAGED_MCP_CALL_DEPTH_ENV
            )
            .into());
        }
    };
    if call_depth > 0 {
        return Err(format!(
            "a2a-bridge mcp: managed-agent MCP loopback is unsupported ({}={call_depth}); invoke `a2a-bridge mcp` from an external controller",
            bridge_core::mcp::MANAGED_MCP_CALL_DEPTH_ENV
        )
        .into());
    }

    let config_path = require_config_path(explicit_config)?;
    let config_path = std::fs::canonicalize(&config_path).map_err(|e| {
        format!(
            "a2a-bridge: cannot resolve config path {}: {e}",
            config_path.display()
        )
    })?;
    let examples_policy = finalize_examples_policy(examples_policy, &project_markers)?;
    let validation = validate_config_file(
        &config_path,
        examples_policy,
        &project_markers,
        ValidationScope::Startup,
    )
    .map_err(|e| format!("mcp: config validation failed: {e}"))?;
    for warning in validation.warnings {
        eprintln!("a2a-bridge mcp: warning: {warning}");
    }

    let host = bridge_core::liveness::host_id();
    let instance_id = format!("{}-{}", std::process::id(), implement::nonce(8));
    let lease = bridge_core::liveness::acquire_lease(&instance_id)
        .map_err(|e| format!("mcp: acquire run lease: {e}"))?;
    let run = bridge_core::run_identity::RunHandle {
        instance_id,
        host: host.clone(),
        lease: lease.path().to_string_lossy().to_string(),
        start: epoch_secs(),
    };

    let raw = std::fs::read_to_string(&config_path)?;
    let governance_config::ServedStartup {
        config: cfg,
        snapshot,
        policy: budget_policy,
    } = governance_config::served_startup(&raw)?;
    let worktree_cfg = resolve_worktree_runtime_cfg(&cfg).map_err(|e| format!("mcp: {e}"))?;

    let policy = make_policy(&cfg.server);
    let perm_registry = PermissionRegistry::new();
    let perm_timeout = permission_timeout_ms(&cfg.server);
    let spawn: BoundObservedSpawnFn = make_spawn_fn(
        Arc::clone(&policy) as Arc<dyn PolicyEngine>,
        config_path.clone(),
        run.clone(),
        Some(Arc::clone(&perm_registry)),
        perm_timeout,
        worktree_cfg.clone(),
        None,
    );

    // mcp never runs [verify] (implement-only) — nothing to include here.
    recover_orphans(&snapshot, &config_path, &host, None);
    if let Some(wc) = &worktree_cfg {
        bridge_worktree::sweep::sweep_orphans_async(
            wc.root.clone(),
            host.clone(),
            &bridge_core::liveness::FsLeaseProbe,
        )
        .await;
    }
    // Long-lived: retire a shared adapter process (and its agent-side children) once it idles.
    let registry = Arc::new(
        Registry::new_bound_observed(snapshot, spawn)?
            .with_idle_ttl(Duration::from_secs(cfg.server.adapter_idle_ttl_secs)),
    );

    let base = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let wf_map = cfg.load_workflows(base)?;
    let executor = Arc::new(bridge_workflow::executor::WorkflowExecutor::new(
        Arc::clone(&registry) as _,
    ));

    let clock: Arc<dyn bridge_coordinator::clock::Clock> =
        Arc::new(bridge_coordinator::clock::SystemClock);
    let warm_ttl = cfg.server.warm_idle_ttl_secs;
    let registry_for_sessions: Arc<dyn AgentRegistry> = registry.clone();
    let session_manager = Arc::new(
        bridge_coordinator::session_manager::SessionManager::new_with_clock(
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

    let resume_cap = cfg
        .store
        .as_ref()
        .and_then(|s| s.resume_attempt_cap)
        .unwrap_or(3);
    let resolve_rel = |p: &std::path::Path| {
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            base.join(p)
        }
    };
    let store_path: Option<PathBuf> = match (&store_override, cfg.store.as_ref()) {
        (Some(p), _) => Some(resolve_rel(p)),
        (None, Some(s)) => Some(resolve_rel(std::path::Path::new(&s.path))),
        (None, None) => None,
    };
    let custody_store_files: Vec<PathBuf> = store_path.iter().cloned().collect();
    let (session_store, task_store, workflow_history): McpStores = match store_path {
        Some(path) => {
            let opened = SqliteStore::open_shared_history(&path).map_err(|error| {
                format!(
                    "a2a-bridge mcp: cannot open task/history store {path:?} ({error:?}); \
                     is another a2a-bridge serve/mcp already running on this store?"
                )
            });
            #[cfg(test)]
            history_route_witness("Mcp", "ConfiguredShared");
            let sqlite = Arc::new(opened?);
            (sqlite.clone() as _, sqlite.clone() as _, Ok(sqlite as _))
        }
        None => {
            let selection = bridge_store::sqlite::select_platform_history().map_err(|error| {
                format!(
                    "a2a-bridge mcp: cannot select owner-private store ({})",
                    error.reason.as_str()
                )
            })?;
            let path = selection.path().to_path_buf();
            let opened = selection.open_lifetime().map_err(|error| {
                format!("a2a-bridge mcp: cannot open owner-private store {path:?} ({error:?})")
            });
            #[cfg(test)]
            history_route_witness("Mcp", "SelectedLifetime");
            let sqlite = Arc::new(opened?);
            (sqlite.clone() as _, sqlite.clone() as _, Ok(sqlite as _))
        }
    };

    cfg.metrics_config()?;
    let allowed_cwd_root = cfg
        .allowed_cwd_root
        .as_deref()
        .map(bridge_core::session_cwd::SessionCwd::parse)
        .transpose()
        .map_err(|e| format!("a2a-bridge mcp: invalid allowed_cwd_root: {e:?}"))?;
    let observer: Arc<dyn bridge_core::ports::Observer> = Arc::new(bridge_observ::NoopObserver);
    let batch =
        batch_runtime(&cfg, Arc::clone(&observer)).map_err(|e| format!("a2a-bridge mcp: {e}"))?;
    let workflow_admission = build_workflow_admission(
        &cfg,
        Arc::clone(&registry) as Arc<dyn AgentRegistry>,
        &config_path,
        worktree_cfg.as_ref(),
        &[],
        &custody_store_files,
    )?;

    let coordinator = build_coordinator(
        &cfg,
        budget_policy.clone(),
        cfg.billing_provider_v1()?,
        session_manager,
        executor,
        wf_map,
        task_store,
        session_store,
        Arc::clone(&policy) as Arc<dyn PolicyEngine>,
        Arc::clone(&registry) as Arc<dyn AgentRegistry>,
        clock,
        allowed_cwd_root,
        batch,
        observer,
        resume_cap,
        false,
        512,
        workflow_history,
        workflow_admission,
        Arc::clone(&perm_registry),
        warm_ttl,
    )?;

    if budget_policy.is_some() {
        eprintln!("a2a-bridge: recovery disabled under caps; outstanding records preserved");
    } else {
        coordinator.resume().await?;
    }
    bridge_mcp::serve_with_eof_grace_until(
        tokio::io::stdin(),
        tokio::io::stdout(),
        coordinator,
        cfg.server.mcp_eof_grace(),
        wait_for_stop_signal(),
    )
    .await?;
    Ok(())
}

/// Resolves on SIGTERM or SIGINT. Handlers are installed only when this future is first polled
/// (the EOF grace), so signal behaviour while serving is unchanged.
async fn wait_for_stop_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let (Ok(mut term), Ok(mut int)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) else {
        // No handlers: the default disposition still ends the process on a signal.
        return std::future::pending().await;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
}

/// Read a task input from a file path, or stdin when `path` is "-". Returns the raw String.
fn read_input(path: &str) -> Result<String, BoxError> {
    if path == "-" {
        let mut s = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)?;
        Ok(s)
    } else {
        Ok(std::fs::read_to_string(path)?)
    }
}

#[derive(serde::Serialize)]
struct BriefLintArtifact<'a> {
    schema_version: u32,
    strict: bool,
    report: &'a bridge_core::brief_lint::BriefLintReport,
}

fn brief_lint_artifact_json(
    report: &bridge_core::brief_lint::BriefLintReport,
    strict: bool,
) -> Result<String, BoxError> {
    let artifact = BriefLintArtifact {
        schema_version: 1,
        strict,
        report,
    };
    serde_json::to_string_pretty(&artifact).map_err(|e| e.into())
}

fn brief_lint_severity_label(severity: bridge_core::brief_lint::BriefLintSeverity) -> &'static str {
    match severity {
        bridge_core::brief_lint::BriefLintSeverity::Warn => "WARN",
        bridge_core::brief_lint::BriefLintSeverity::Violation => "VIOLATION",
    }
}

fn report_brief_lint(
    command: &str,
    input_label: &str,
    report: &bridge_core::brief_lint::BriefLintReport,
    strict: bool,
) {
    if report.is_empty() {
        return;
    }
    eprintln!(
        "[brief-lint] {command} input {input_label:?}: {} finding(s)",
        report.findings.len()
    );
    for finding in &report.findings {
        let location = finding
            .line
            .map(|line| format!(" line {line}"))
            .unwrap_or_default();
        eprintln!(
            "[brief-lint] {} {:?} {}{}: {}",
            brief_lint_severity_label(finding.severity),
            finding.rule,
            finding.name,
            location,
            finding.message
        );
        if let Some(excerpt) = &finding.excerpt {
            eprintln!("[brief-lint]   {excerpt}");
        }
    }
    if !strict && report.has_violations() {
        eprintln!("[brief-lint] continuing; pass --strict-brief to abort on VIOLATION findings");
    }
}

fn enforce_strict_brief_lint(
    command: &str,
    report: &bridge_core::brief_lint::BriefLintReport,
    strict: bool,
) -> Result<(), BoxError> {
    if strict && report.has_violations() {
        return Err(format!(
            "{command}: --strict-brief rejected input with VIOLATION brief-lint finding(s)"
        )
        .into());
    }
    Ok(())
}

fn run_workflow_brief_lint_artifact_path(out: &Path) -> PathBuf {
    out.with_extension("brief-lint.json")
}

/// Returns the git directory used as the run artifact surface.
///
/// Linked worktrees have a `.git` file that points at the worktree-specific git
/// directory; artifacts intentionally follow that pointer so concurrent
/// worktrees keep isolated run surfaces instead of coalescing under the common
/// repository git dir.
fn repo_git_dir(root: &Path) -> Option<PathBuf> {
    let git = root.join(".git");
    if git.is_dir() {
        return Some(git);
    }
    if git.is_file() {
        let raw = std::fs::read_to_string(&git).ok()?;
        let gitdir = raw.strip_prefix("gitdir:")?.trim();
        if gitdir.is_empty() {
            return None;
        }
        let gitdir = PathBuf::from(gitdir);
        return Some(if gitdir.is_absolute() {
            gitdir
        } else {
            root.join(gitdir)
        });
    }
    None
}

fn run_workflow_brief_lint_run_artifact_path(root: &Path, run_id: &str) -> Option<PathBuf> {
    Some(
        repo_git_dir(root)?
            .join("a2a-bridge")
            .join("run-workflow")
            .join(run_id)
            .join("brief-lint.json"),
    )
}

fn run_workflow_harvest_audit_artifact_path(root: &Path, run_id: &str) -> Option<PathBuf> {
    Some(
        repo_git_dir(root)?
            .join("a2a-bridge")
            .join("run-workflow")
            .join(run_id)
            .join("harvest-audit.sqlite"),
    )
}

fn run_workflow_harvest_audit_store(
    cfg: &RegistryConfig,
    configured_store: Option<Arc<SqliteStore>>,
    config_base: &Path,
    run_artifact_root: &Path,
    run_id: &str,
    enabled: bool,
) -> Result<
    (
        Arc<dyn bridge_core::harvest::HarvestAuditStore>,
        Option<PathBuf>,
    ),
    BoxError,
> {
    if !enabled {
        return Ok((Arc::new(bridge_core::harvest::NoopHarvestAuditStore), None));
    }

    let (store_path, create_artifact_parent) = match cfg.store.as_ref() {
        Some(store) => {
            let path = Path::new(&store.path);
            let path = if path.is_absolute() {
                path.to_path_buf()
            } else {
                config_base.join(path)
            };
            (path, false)
        }
        None => (
            run_workflow_harvest_audit_artifact_path(run_artifact_root, run_id).unwrap_or_else(
                || std::env::temp_dir().join(format!("a2a-bridge-{run_id}-harvest-audit.sqlite")),
            ),
            true,
        ),
    };

    if create_artifact_parent {
        let parent = store_path.parent().ok_or_else(|| {
            format!(
                "run-workflow: harvest audit artifact has no parent: {:?}",
                store_path
            )
        })?;
        std::fs::create_dir_all(parent).map_err(|e| {
            format!(
                "run-workflow: cannot create harvest audit artifact directory {:?}: {e}",
                parent
            )
        })?;
    }

    let sqlite = match cfg.store.as_ref() {
        Some(_) => configured_store.ok_or_else(|| {
            format!(
                "run-workflow: configured history store {:?} was not admitted; refusing untyped harvest reopen",
                store_path
            )
        })?,
        None => Arc::new(SqliteStore::open(&store_path).map_err(|e| {
            format!(
                "run-workflow: cannot open harvest audit store {:?}: {e:?}",
                store_path
            )
        })?),
    };
    let task_store: Arc<dyn bridge_core::task_store::TaskStore> = sqlite;
    let audit_store: Arc<dyn bridge_core::harvest::HarvestAuditStore> = Arc::new(
        bridge_core::task_store::TaskStoreHarvestAuditStore::new(task_store),
    );
    Ok((audit_store, Some(store_path)))
}

fn write_brief_lint_json_artifact(
    path: &Path,
    json: &str,
    create_parent: bool,
) -> Result<(), BoxError> {
    if create_parent {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create brief-lint artifact dir {}: {e}", parent.display()))?;
        }
    }
    std::fs::write(path, json)
        .map_err(|e| format!("write brief-lint artifact {}: {e}", path.display()).into())
}

fn write_run_workflow_brief_lint_artifact(
    out_path: Option<&Path>,
    run_artifact_root: Option<&Path>,
    run_id: Option<&str>,
    report: &bridge_core::brief_lint::BriefLintReport,
    strict: bool,
) {
    let json = match brief_lint_artifact_json(report, strict) {
        Ok(json) => json,
        Err(e) => {
            eprintln!("[brief-lint] artifact write failed: {e}");
            return;
        }
    };

    if let (Some(root), Some(run_id)) = (run_artifact_root, run_id) {
        match run_workflow_brief_lint_run_artifact_path(root, run_id) {
            Some(artifact) => match write_brief_lint_json_artifact(&artifact, &json, true) {
                Ok(()) => eprintln!("[brief-lint] wrote artifact {}", artifact.display()),
                Err(e) => eprintln!("[brief-lint] artifact write failed: {e}"),
            },
            None => eprintln!(
                "[brief-lint] artifact write skipped: no git artifact surface under {}",
                root.display()
            ),
        }
    }

    if let Some(out) = out_path {
        let artifact = run_workflow_brief_lint_artifact_path(out);
        match write_brief_lint_json_artifact(&artifact, &json, false) {
            Ok(()) => eprintln!("[brief-lint] wrote artifact {}", artifact.display()),
            Err(e) => eprintln!("[brief-lint] artifact write failed: {e}"),
        }
    }
}

fn write_implement_brief_lint_artifact(
    clone: &Path,
    report: &bridge_core::brief_lint::BriefLintReport,
    strict: bool,
) {
    if report.is_empty() {
        return;
    }
    let artifact_dir = clone.join(".git").join("a2a-bridge");
    let artifact = artifact_dir.join("brief-lint.json");
    let result = (|| -> Result<(), BoxError> {
        std::fs::create_dir_all(&artifact_dir).map_err(|e| {
            format!(
                "create brief-lint artifact dir {}: {e}",
                artifact_dir.display()
            )
        })?;
        let json = brief_lint_artifact_json(report, strict)?;
        std::fs::write(&artifact, json)
            .map_err(|e| format!("write brief-lint artifact {}: {e}", artifact.display()))?;
        Ok(())
    })();
    match result {
        Ok(()) => eprintln!("[brief-lint] wrote artifact {}", artifact.display()),
        Err(e) => eprintln!("[brief-lint] artifact write failed: {e}"),
    }
}

const VALIDATE_USAGE: &str = "\
usage: a2a-bridge validate [--config <path>] [--examples-policy off|warn|deny] [--project-marker <text>]...
       a2a-bridge validate --repo-hygiene [--artifact-allowlist <path>]

Validate a bridge config without spawning agents. This parses the config, eagerly resolves
workflow prompt files and named prompts, validates workflow DAGs, builds the registry snapshot,
and runs the registry validation gate.

Examples policy: configs/prompts/workflows owned by another codebase should live in that
codebase, or in /tmp (or /private/tmp on macOS) for disposable local runs. Use
--examples-policy deny with one or more --project-marker values in CI or cleanup gates to
reject project-specific workflow material under an examples/ directory. Passing
--project-marker without --examples-policy implies warn.

Repo hygiene: --repo-hygiene rejects untracked root examples/*.toml and prompts/*.md,
rejects tracked root workflow artifacts not listed in .github/workflow-artifact-allowlist.txt,
rejects stale allowlist entries, and validates tracked root examples/*.toml configs.
Staged but uncommitted root artifacts are treated as tracked and require an intentional allowlist
update before commit.
--repo-hygiene cannot be combined with --config, --examples-policy, or --project-marker.
--artifact-allowlist is valid only with --repo-hygiene; relative paths are resolved from the
Git repository root.

Scope: validate covers config parsing, workflows, prompts, registry startup, serve/mcp startup
sections, language profile syntax, and may run a local git root check for [worktrees]. It does
not execute agent or container subprocesses. [implement], [review], [merge], and [verify]
details are checked by their owning subcommands when invoked.
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExamplesPolicy {
    Off,
    Warn,
    Deny,
}

impl ExamplesPolicy {
    fn parse(s: &str) -> Result<Self, BoxError> {
        match s {
            "off" => Ok(Self::Off),
            "warn" => Ok(Self::Warn),
            "deny" => Ok(Self::Deny),
            other => {
                Err(format!("invalid --examples-policy {other:?} (expected off|warn|deny)").into())
            }
        }
    }
}

fn finalize_examples_policy(
    mode: Option<ExamplesPolicy>,
    markers: &[String],
) -> Result<ExamplesPolicy, BoxError> {
    if markers.iter().any(|marker| marker.trim().is_empty()) {
        return Err("examples policy markers must be non-empty".into());
    }
    match mode {
        Some(ExamplesPolicy::Warn | ExamplesPolicy::Deny) if markers.is_empty() => Err(
            "examples policy requires at least one --project-marker when mode is warn or deny"
                .into(),
        ),
        Some(mode) => Ok(mode),
        None if markers.is_empty() => Ok(ExamplesPolicy::Off),
        None => Ok(ExamplesPolicy::Warn),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValidationScope {
    Startup,
    Full,
}

#[derive(Debug)]
struct ConfigValidationReport {
    config_path: PathBuf,
    agent_count: usize,
    workflow_count: usize,
    prompt_count: usize,
    warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ValidateMode {
    Config {
        config: PathBuf,
        examples_policy: ExamplesPolicy,
        project_markers: Vec<String>,
    },
    RepoHygiene {
        allowlist_path: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RepoHygieneReport {
    allowlist_path: PathBuf,
    allowlist_rel: String,
    tracked_artifact_count: usize,
    validated_example_config_count: usize,
}

#[cfg(test)]
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf()
}

fn examples_ancestor(path: &Path) -> Option<PathBuf> {
    let mut cursor = path.parent();
    while let Some(dir) = cursor {
        if dir.file_name().and_then(|s| s.to_str()) == Some("examples") {
            return Some(dir.to_path_buf());
        }
        cursor = dir.parent();
    }
    None
}

fn contains_project_marker(text: &str, markers: &[String]) -> bool {
    let lower = text.to_ascii_lowercase();
    markers
        .iter()
        .any(|marker| lower.contains(&marker.to_ascii_lowercase()))
}

fn has_project_marker_in_examples(config_path: &Path, raw: &str, markers: &[String]) -> bool {
    if markers.is_empty() {
        return false;
    }
    let Ok(config) = std::fs::canonicalize(config_path) else {
        return false;
    };
    if examples_ancestor(&config).is_none() {
        return false;
    }
    contains_project_marker(raw, markers)
}

fn examples_policy_warning_for_config(config_path: &Path) -> Vec<String> {
    let Some(examples) = examples_ancestor(config_path) else {
        return Vec::new();
    };
    vec![format!(
        "{} appears to contain project-specific workflow material under examples/ directory {}; \
         keep owning-project configs, prompts, and workflows in that project's repo (for example \
         tools/a2a-bridge/) or in {DISPOSABLE_ARTIFACT_DEST} for disposable local runs",
        config_path.display(),
        examples.display()
    )]
}

fn validate_config_file(
    config_path: &Path,
    examples_policy: ExamplesPolicy,
    project_markers: &[String],
    scope: ValidationScope,
) -> Result<ConfigValidationReport, BoxError> {
    let config_path = std::fs::canonicalize(config_path)
        .map_err(|e| format!("cannot resolve config path {}: {e}", config_path.display()))?;
    let raw = std::fs::read_to_string(&config_path)
        .map_err(|e| format!("read {}: {e}", config_path.display()))?;

    validate_config_contents(&config_path, &raw, examples_policy, project_markers, scope)
        .map(|(report, _)| report)
}

/// Validate one already-pinned config byte snapshot and return the exact registry snapshot it
/// produced. Security-sensitive local commands use this seam so validation and execution cannot
/// silently reopen different config contents between phases.
pub(crate) fn validate_config_contents(
    config_path: &Path,
    raw: &str,
    examples_policy: ExamplesPolicy,
    project_markers: &[String],
    scope: ValidationScope,
) -> Result<
    (
        ConfigValidationReport,
        bridge_core::domain::RegistrySnapshot,
    ),
    BoxError,
> {
    let cfg = RegistryConfig::parse(raw).map_err(|e| format!("config parse: {e}"))?;
    cfg.custody.validate()?;
    let base = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let workflows = cfg
        .load_workflows(base)
        .map_err(|e| format!("workflow load: {e}"))?;
    let named_prompts = config::resolve_prompt_registry(&cfg.prompts, base)
        .map_err(|e| format!("prompt registry: {e}"))?;
    let warnings = match examples_policy {
        ExamplesPolicy::Off => Vec::new(),
        ExamplesPolicy::Warn | ExamplesPolicy::Deny => {
            let config_in_examples = examples_ancestor(config_path).is_some();
            let raw_match = has_project_marker_in_examples(config_path, raw, project_markers);
            let workflow_prompt_match = workflows.values().any(|workflow| {
                workflow
                    .nodes
                    .iter()
                    .any(|node| contains_project_marker(&node.prompt_template, project_markers))
            });
            let named_prompt_match = named_prompts
                .values()
                .any(|prompt| contains_project_marker(&prompt.template, project_markers));
            if config_in_examples && (raw_match || workflow_prompt_match || named_prompt_match) {
                examples_policy_warning_for_config(config_path)
            } else {
                Vec::new()
            }
        }
    };
    if examples_policy == ExamplesPolicy::Deny && !warnings.is_empty() {
        return Err(format!("examples policy denied: {}", warnings.join("; ")).into());
    }
    if scope == ValidationScope::Full {
        cfg.language_profiles()
            .map_err(|e| format!("language profiles: {e}"))?;
    }
    validate_worktree_runtime_cfg(&cfg).map_err(|e| e.to_string())?;
    cfg.metrics_config().map_err(|e| e.to_string())?;
    batch_runtime(&cfg, Arc::new(bridge_observ::NoopObserver)).map_err(|e| e.to_string())?;
    let agent_count = cfg.agents.len();
    let prompt_count = cfg.prompts.len();
    let workflow_count = workflows.len();
    let snap = cfg
        .into_validation_snapshot()
        .map_err(|e| format!("registry snapshot: {e}"))?;

    // Registry::new validates the snapshot without resolving any agent. Keep the validate path explicit:
    // if this invariant changes, the no-op spawn fails instead of starting agents or containers.
    let spawn: SpawnFn = Arc::new(|_| {
        Box::pin(async {
            Err(BridgeError::ConfigInvalid {
                reason: "validate must not spawn agents".into(),
            })
        })
    });
    bridge_registry::registry::Registry::new(snap.clone(), spawn)
        .map_err(|e| format!("registry: {}", e.client_message()))?;

    Ok((
        ConfigValidationReport {
            config_path: config_path.to_path_buf(),
            agent_count,
            workflow_count,
            prompt_count,
            warnings,
        },
        snap,
    ))
}

/// Validate only the registry surface consumed by the one-agent `smoke` and local `fallback-plan`
/// commands. Workflows, prompt files, metrics, worktrees, and batch configuration cannot affect those
/// commands and are deliberately not reopened as unbound side inputs.
pub(crate) fn validate_registry_config_contents(
    raw: &str,
) -> Result<bridge_core::domain::RegistrySnapshot, BoxError> {
    let snapshot = RegistryConfig::parse(raw)
        .map_err(|error| format!("config parse: {error}"))?
        .into_snapshot()
        .map_err(|error| format!("registry snapshot: {error}"))?;
    let spawn: SpawnFn = Arc::new(|_| {
        Box::pin(async {
            Err(BridgeError::ConfigInvalid {
                reason: "registry-only validation must not spawn agents".into(),
            })
        })
    });
    bridge_registry::registry::Registry::new(snapshot.clone(), spawn)
        .map_err(|error| format!("registry: {}", error.client_message()))?;
    Ok(snapshot)
}

fn parse_validate_args(args: &[String]) -> Result<ValidateMode, BoxError> {
    let mut config = None;
    let mut repo_hygiene = false;
    let mut allowlist_path = None;
    let mut examples_policy = None;
    let mut project_markers = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--config" => {
                config = Some(
                    it.next()
                        .ok_or("validate: --config requires a <path>")?
                        .into(),
                );
            }
            "--repo-hygiene" => {
                repo_hygiene = true;
            }
            "--artifact-allowlist" => {
                allowlist_path = Some(
                    it.next()
                        .ok_or("validate: --artifact-allowlist requires a <path>")?
                        .into(),
                );
            }
            "--examples-policy" => {
                examples_policy = Some(ExamplesPolicy::parse(
                    it.next()
                        .ok_or("validate: --examples-policy requires off|warn|deny")?,
                )?);
            }
            "--project-marker" => {
                project_markers.push(
                    it.next()
                        .ok_or("validate: --project-marker requires a value")?
                        .to_string(),
                );
            }
            other => {
                return Err(format!("validate: unknown flag {other:?}\n{VALIDATE_USAGE}").into());
            }
        }
    }

    if repo_hygiene {
        let mut conflicts = Vec::new();
        if config.is_some() {
            conflicts.push("--config");
        }
        if examples_policy.is_some() {
            conflicts.push("--examples-policy");
        }
        if !project_markers.is_empty() {
            conflicts.push("--project-marker");
        }
        if !conflicts.is_empty() {
            return Err(format!(
                "validate: --repo-hygiene cannot be combined with {}\n{VALIDATE_USAGE}",
                conflicts.join(", ")
            )
            .into());
        }
        return Ok(ValidateMode::RepoHygiene { allowlist_path });
    }

    if allowlist_path.is_some() {
        return Err(format!(
            "validate: --artifact-allowlist requires --repo-hygiene\n{VALIDATE_USAGE}"
        )
        .into());
    }

    Ok(ValidateMode::Config {
        config: config.unwrap_or_else(|| PathBuf::from(CONFIG_PATH)),
        examples_policy: finalize_examples_policy(examples_policy, &project_markers)?,
        project_markers,
    })
}

fn git_output(repo_root: &Path, argv: &[&str]) -> Result<String, BoxError> {
    // Source-repository Git: require success while adapting the error type.
    let out = implement::run_git(Some(repo_root), argv)
        .map_err(|e| format!("git {}: {e}", argv.join(" ")))?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            argv.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )
        .into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn repo_root_from_git(start_cwd: &Path) -> Result<PathBuf, BoxError> {
    let root = git_output(start_cwd, &["rev-parse", "--show-toplevel"])?;
    Ok(PathBuf::from(root))
}

fn artifact_allowlist_regeneration_command(allowlist_rel: &str) -> String {
    format!(
        "git ls-files ':(glob)examples/*.toml' ':(glob)prompts/*.md' | LC_ALL=C sort > {}",
        shell_single_quote(allowlist_rel)
    )
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn is_root_example_config_path(path: &str) -> bool {
    if let Some(name) = path.strip_prefix("examples/") {
        !name.is_empty() && !name.contains('/') && name.ends_with(".toml")
    } else {
        false
    }
}

fn is_root_prompt_path(path: &str) -> bool {
    if let Some(name) = path.strip_prefix("prompts/") {
        !name.is_empty() && !name.contains('/') && name.ends_with(".md")
    } else {
        false
    }
}

fn is_root_workflow_artifact_path(path: &str) -> bool {
    is_root_example_config_path(path) || is_root_prompt_path(path)
}

fn parse_artifact_allowlist(raw: &str) -> Result<BTreeSet<String>, BoxError> {
    if raw
        .lines()
        .next()
        .is_some_and(|first_line| first_line.starts_with('\u{FEFF}'))
    {
        return Err("artifact allowlist must not start with a UTF-8 BOM".into());
    }

    let mut entries = BTreeSet::new();
    let mut previous = None::<String>;
    for (idx, line) in raw.lines().enumerate() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let line_no = idx + 1;
        if line.is_empty() {
            return Err(format!("artifact allowlist contains blank line at {line_no}").into());
        }
        if Path::new(line).is_absolute() {
            return Err(format!(
                "artifact allowlist path must be relative at line {line_no}: {line:?}"
            )
            .into());
        }
        if !line.is_ascii() {
            return Err(format!(
                "artifact allowlist path must be ASCII at line {line_no}: {line:?}"
            )
            .into());
        }
        // Root-only by design; nested paths belong in owning projects or a follow-up policy.
        if !is_root_workflow_artifact_path(line) {
            return Err(format!(
                "artifact allowlist path is outside root examples/*.toml or prompts/*.md at line {line_no}: {line:?}"
            )
            .into());
        }
        if !entries.insert(line.to_string()) {
            return Err(format!("artifact allowlist contains duplicate entry {line:?}").into());
        }
        if previous.as_ref().is_some_and(|prev| line < prev.as_str()) {
            return Err(format!(
                "artifact allowlist is not sorted at line {line_no}: {line:?} sorts before {:?}",
                previous.as_deref().unwrap_or("")
            )
            .into());
        }
        previous = Some(line.to_string());
    }
    Ok(entries)
}

fn read_artifact_allowlist(path: &Path, allowlist_rel: &str) -> Result<BTreeSet<String>, BoxError> {
    let raw = std::fs::read_to_string(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!(
                "artifact allowlist not found at {}; regenerate it from the repository root with:\n  {}",
                path.display(),
                artifact_allowlist_regeneration_command(allowlist_rel)
            )
        } else {
            format!("read artifact allowlist {}: {e}", path.display())
        }
    })?;
    parse_artifact_allowlist(&raw)
}

fn repo_relative_path_string(repo_root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(repo_root).ok()?;
    if rel.components().any(|component| {
        matches!(
            component,
            std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_)
        )
    }) {
        return None;
    }
    Some(rel.to_string_lossy().replace('\\', "/"))
}

fn require_repo_relative_path_string(repo_root: &Path, path: &Path) -> Result<String, BoxError> {
    repo_relative_path_string(repo_root, path).ok_or_else(|| {
        format!(
            "repo hygiene: artifact allowlist {} must live under repository root {}",
            path.display(),
            repo_root.display()
        )
        .into()
    })
}

fn git_lines_set(output: &str) -> BTreeSet<String> {
    output
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

fn tracked_root_artifacts(repo_root: &Path) -> Result<BTreeSet<String>, BoxError> {
    let output = git_output(
        repo_root,
        &[
            "ls-files",
            "--",
            ":(glob)examples/*.toml",
            ":(glob)prompts/*.md",
        ],
    )?;
    Ok(git_lines_set(&output))
}

fn untracked_root_artifacts(repo_root: &Path) -> Result<Vec<String>, BoxError> {
    let output = git_output(
        repo_root,
        &[
            "ls-files",
            "--others",
            "--",
            ":(glob)examples/*.toml",
            ":(glob)prompts/*.md",
        ],
    )?;
    let mut artifacts: Vec<_> = output
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    artifacts.sort();
    Ok(artifacts)
}

fn ensure_allowlist_tracked(
    repo_root: &Path,
    allowlist_path: &Path,
    allowlist_rel: &str,
) -> Result<(), BoxError> {
    if is_root_workflow_artifact_path(allowlist_rel) {
        return Err(format!(
            "repo hygiene: artifact allowlist path {allowlist_rel} is itself a workflow artifact; move the allowlist outside examples/ and prompts/"
        )
        .into());
    }
    let file_tracking_result =
        git_lines_set(&git_output(repo_root, &["ls-files", "--", allowlist_rel])?);
    if file_tracking_result.contains(allowlist_rel) {
        return Ok(());
    }
    if !allowlist_path.exists() {
        return Err(format!(
            "artifact allowlist not found at {}; regenerate it from the repository root with:\n  {}",
            allowlist_path.display(),
            artifact_allowlist_regeneration_command(allowlist_rel)
        )
        .into());
    }
    Err(format!(
        "repo hygiene: artifact allowlist {allowlist_rel} is not tracked by git; add it before relying on validate --repo-hygiene in CI"
    )
    .into())
}

fn ensure_allowlist_within_repo(repo_root: &Path, allowlist_path: &Path) -> Result<(), BoxError> {
    let canonical_allowlist = match allowlist_path.canonicalize() {
        Ok(path) => path,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(format!(
                "repo hygiene: resolve artifact allowlist {}: {e}",
                allowlist_path.display()
            )
            .into());
        }
    };
    let canonical_repo = repo_root.canonicalize().map_err(|e| {
        format!(
            "repo hygiene: resolve repository root {}: {e}",
            repo_root.display()
        )
    })?;
    if !canonical_allowlist.starts_with(&canonical_repo) {
        return Err(format!(
            "repo hygiene: artifact allowlist {} resolves outside repository root {}",
            allowlist_path.display(),
            repo_root.display()
        )
        .into());
    }
    Ok(())
}

fn unstaged_hygiene_paths(repo_root: &Path, allowlist_rel: &str) -> Result<Vec<String>, BoxError> {
    let output = git_output(
        repo_root,
        &[
            "diff",
            "--name-only",
            "--",
            ":(glob)examples/*.toml",
            ":(glob)prompts/*.md",
            allowlist_rel,
        ],
    )?;
    let mut paths: Vec<_> = output
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    paths.sort();
    Ok(paths)
}

fn resolve_artifact_allowlist_path(repo_root: &Path, allowlist_path: Option<&Path>) -> PathBuf {
    let path = allowlist_path.unwrap_or_else(|| Path::new(DEFAULT_ARTIFACT_ALLOWLIST_PATH));
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        repo_root.join(path)
    }
}

fn ensure_artifact_allowlist_matches(
    tracked: &BTreeSet<String>,
    allowlist: &BTreeSet<String>,
    allowlist_rel: &str,
) -> Result<(), BoxError> {
    let missing: Vec<_> = tracked.difference(allowlist).cloned().collect();
    let stale: Vec<_> = allowlist.difference(tracked).cloned().collect();
    if missing.is_empty() && stale.is_empty() {
        return Ok(());
    }

    let mut msg =
        String::from("repo hygiene: tracked root workflow artifacts and allowlist differ");
    if !missing.is_empty() {
        msg.push_str("\ntracked artifacts missing from allowlist:");
        for path in &missing {
            msg.push_str(&format!("\n  {path}"));
        }
    }
    if !stale.is_empty() {
        msg.push_str("\nallowlist entries without tracked files:");
        for path in &stale {
            msg.push_str(&format!("\n  {path}"));
        }
    }
    msg.push_str("\nmove project-owned files to their owning repo, or intentionally update the artifact allowlist from the repository root with:");
    msg.push_str(&format!(
        "\n  {}",
        artifact_allowlist_regeneration_command(allowlist_rel)
    ));
    Err(msg.into())
}

fn validate_repo_hygiene_at(
    repo_root: &Path,
    allowlist_path: Option<&Path>,
) -> Result<RepoHygieneReport, BoxError> {
    let allowlist_path = resolve_artifact_allowlist_path(repo_root, allowlist_path);
    let allowlist_rel = require_repo_relative_path_string(repo_root, &allowlist_path)?;

    let untracked = untracked_root_artifacts(repo_root)?;
    if !untracked.is_empty() {
        let mut msg = format!(
            "repo hygiene: untracked root workflow artifacts found; move generated or project-specific files to the owning project repo or {DISPOSABLE_ARTIFACT_DEST}:"
        );
        for path in &untracked {
            msg.push_str(&format!("\n  {path}"));
        }
        return Err(msg.into());
    }

    let unstaged = unstaged_hygiene_paths(repo_root, &allowlist_rel)?;
    if !unstaged.is_empty() {
        let mut msg = String::from(
            "repo hygiene: unstaged changes found in guarded workflow artifact paths; stage or revert them before running validate --repo-hygiene:",
        );
        for path in &unstaged {
            msg.push_str(&format!("\n  {path}"));
        }
        return Err(msg.into());
    }

    let tracked = tracked_root_artifacts(repo_root)?;
    ensure_allowlist_tracked(repo_root, &allowlist_path, &allowlist_rel)?;
    ensure_allowlist_within_repo(repo_root, &allowlist_path)?;
    let allowlist = read_artifact_allowlist(&allowlist_path, &allowlist_rel)?;
    // ASCII-only artifact pathnames are an intentional repo invariant; Rust str ordering matches
    // `LC_ALL=C sort` for the current allowlist under that invariant.
    ensure_artifact_allowlist_matches(&tracked, &allowlist, &allowlist_rel)?;

    let mut validated_example_config_count = 0;
    let mut config_errors = Vec::new();
    // If a root prompts/ file is deleted or renamed, tracked examples/*.toml that reference it must
    // be updated or removed too. This validation intentionally catches stale prompt references.
    for rel in tracked
        .iter()
        .filter(|path| is_root_example_config_path(path))
    {
        validated_example_config_count += 1;
        let path = repo_root.join(rel);
        if let Err(e) = validate_config_file(&path, ExamplesPolicy::Off, &[], ValidationScope::Full)
        {
            config_errors.push(format!("{rel}: {e}"));
        }
    }
    if !config_errors.is_empty() {
        let mut msg = String::from("repo hygiene: tracked example configs failed validation");
        for error in &config_errors {
            msg.push_str(&format!("\n  {error}"));
        }
        return Err(msg.into());
    }

    Ok(RepoHygieneReport {
        allowlist_path,
        allowlist_rel,
        tracked_artifact_count: tracked.len(),
        validated_example_config_count,
    })
}

fn format_repo_hygiene_report(report: &RepoHygieneReport) -> String {
    format!(
        "repository hygiene validated\nallowlist: {}\ntracked_artifacts: {}\nvalidated_example_configs: {}\n",
        report.allowlist_rel, report.tracked_artifact_count, report.validated_example_config_count
    )
}

fn validate_cmd(args: &[String]) -> Result<(), BoxError> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{VALIDATE_USAGE}");
        return Ok(());
    }

    match parse_validate_args(args)? {
        ValidateMode::Config {
            config,
            examples_policy,
            project_markers,
        } => {
            let report = validate_config_file(
                &config,
                examples_policy,
                &project_markers,
                ValidationScope::Full,
            )
            .map_err(|e| {
                let msg = e.to_string();
                if msg.starts_with("cannot resolve config path") {
                    format!(
                        "a2a-bridge: config not found or inaccessible at {}; run `a2a-bridge init` to create one",
                        config.display()
                    )
                } else {
                    format!("validate: {msg}")
                }
            })?;
            println!("validated {}", report.config_path.display());
            println!("agents: {}", report.agent_count);
            println!("workflows: {}", report.workflow_count);
            println!("named_prompts: {}", report.prompt_count);
            for warning in &report.warnings {
                eprintln!("warning: {warning}");
            }
            Ok(())
        }
        ValidateMode::RepoHygiene { allowlist_path } => {
            let cwd = std::env::current_dir().map_err(|e| format!("validate: current dir: {e}"))?;
            let repo_root = repo_root_from_git(&cwd).map_err(|e| format!("validate: {e}"))?;
            let report = validate_repo_hygiene_at(&repo_root, allowlist_path.as_deref())
                .map_err(|e| format!("validate: {e}"))?;
            print!("{}", format_repo_hygiene_report(&report));
            Ok(())
        }
    }
}

const PROMPT_USAGE: &str = "\
usage: a2a-bridge prompt list [--config <path>]
       a2a-bridge prompt show <id> [--config <path>]

Inspect the named prompt registry ([[prompts]]). `list` shows ids + descriptions;
`show <id>` prints the raw template. Default config is ./a2a-bridge.toml.";

/// Core for `prompt list`: read prompts (NO file I/O on `file=`), validate ids + reject dups, sort by id.
fn prompt_list_lines(config_path: &std::path::Path) -> Result<Vec<String>, BoxError> {
    use bridge_core::ids::PromptId;
    let raw = std::fs::read_to_string(config_path)
        .map_err(|e| format!("prompt: read {config_path:?}: {e}"))?;
    let prompts = config::parse_prompts_only(&raw).map_err(|e| format!("{e}"))?;
    let mut by_id: std::collections::BTreeMap<PromptId, Option<String>> =
        std::collections::BTreeMap::new();
    for p in &prompts {
        let id = PromptId::parse(p.id.clone())
            .map_err(|_| format!("prompt id {:?} is invalid", p.id))?;
        if by_id.insert(id, p.description.clone()).is_some() {
            return Err(format!("duplicate prompt id {:?}", p.id).into());
        }
    }
    Ok(by_id
        .into_iter()
        .map(|(id, desc)| {
            format!(
                "{} — {}",
                id.as_str(),
                desc.as_deref().unwrap_or("(no description)")
            )
        })
        .collect())
}

/// Core for `prompt show <id>`: validate ids + dedup (no read), then resolve ONLY the requested entry.
fn prompt_show_text(config_path: &std::path::Path, id: &str) -> Result<String, BoxError> {
    let raw = std::fs::read_to_string(config_path)
        .map_err(|e| format!("prompt: read {config_path:?}: {e}"))?;
    let prompts = config::parse_prompts_only(&raw).map_err(|e| format!("{e}"))?;
    let mut seen = std::collections::HashSet::new();
    for p in &prompts {
        bridge_core::ids::PromptId::parse(p.id.clone())
            .map_err(|_| format!("prompt id {:?} is invalid", p.id))?;
        if !seen.insert(p.id.as_str()) {
            return Err(format!("duplicate prompt id {:?}", p.id).into());
        }
    }
    let base = config_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    match prompts.iter().find(|p| p.id == id) {
        Some(entry) => Ok(config::resolve_one(entry, base)
            .map_err(|e| format!("{e}"))?
            .template),
        None => {
            let mut ids: Vec<&str> = prompts.iter().map(|p| p.id.as_str()).collect();
            ids.sort_unstable();
            Err(format!("unknown prompt {id:?}; available: [{}]", ids.join(", ")).into())
        }
    }
}

fn prompt_cmd(args: &[String]) -> Result<(), BoxError> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{PROMPT_USAGE}");
        return Ok(());
    }
    if args.iter().any(|a| a == "--resolved") {
        return Err(
            format!("prompt: --resolved is reserved for a later release\n{PROMPT_USAGE}").into(),
        );
    }
    let mut config = std::path::PathBuf::from(CONFIG_PATH);
    let mut positional: Vec<&String> = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--config" => {
                config = it.next().ok_or("prompt: --config requires a value")?.into();
            }
            s if s.starts_with("--") => {
                return Err(format!("prompt: unknown flag {a:?}\n{PROMPT_USAGE}").into());
            }
            _ => positional.push(a),
        }
    }
    match positional.first().map(|s| s.as_str()) {
        Some("list") => {
            if positional.len() > 1 {
                return Err(format!(
                    "prompt list: unexpected argument {:?}\n{PROMPT_USAGE}",
                    positional[1]
                )
                .into());
            }
            for line in prompt_list_lines(&config)? {
                println!("{line}");
            }
            Ok(())
        }
        Some("show") => {
            let id = positional
                .get(1)
                .ok_or_else(|| format!("prompt show: expected <id>\n{PROMPT_USAGE}"))?;
            if positional.len() > 2 {
                return Err(format!(
                    "prompt show: unexpected argument {:?}\n{PROMPT_USAGE}",
                    positional[2]
                )
                .into());
            }
            print!("{}", prompt_show_text(&config, id)?);
            Ok(())
        }
        Some(other) => Err(format!("prompt: unknown subcommand {other:?}\n{PROMPT_USAGE}").into()),
        None => Err(format!("prompt: missing subcommand\n{PROMPT_USAGE}").into()),
    }
}

fn task_spec_cmd(args: &[String]) -> Result<(), BoxError> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{TASK_SPEC_USAGE}");
        return Ok(());
    }

    let Some(sub) = args.first().map(|s| s.as_str()) else {
        return Err(format!("task-spec: missing subcommand\n{TASK_SPEC_USAGE}").into());
    };

    match sub {
        "schema" => {
            if args.len() > 2 {
                return Err(
                    format!("task-spec schema: too many arguments\n{TASK_SPEC_USAGE}").into(),
                );
            }

            if let Some(task_type) = args.get(1) {
                let schema = bridge_core::task_spec::schema(task_type).ok_or_else(|| {
                    bridge_core::task_spec::TaskSpecError::UnknownType {
                        got: task_type.clone(),
                    }
                    .to_string()
                })?;
                println!("{}: {}", schema.task_type, schema.summary);
                for section in schema.sections {
                    let requirement = if section.required {
                        "REQUIRED"
                    } else {
                        "OPTIONAL"
                    };
                    println!("{} [{}] {}", section.name, requirement, section.description);
                }
            } else {
                for task_type in bridge_core::task_spec::task_types() {
                    if let Some(schema) = bridge_core::task_spec::schema(task_type) {
                        println!("{}: {}", schema.task_type, schema.summary);
                    }
                }
            }
            Ok(())
        }
        "template" => {
            if args.len() != 2 {
                return Err(
                    format!("task-spec template: expected <type>\n{TASK_SPEC_USAGE}").into(),
                );
            }
            let task_type = &args[1];
            let template = bridge_core::task_spec::template(task_type).ok_or_else(|| {
                bridge_core::task_spec::TaskSpecError::UnknownType {
                    got: task_type.clone(),
                }
                .to_string()
            })?;
            print!("{template}");
            Ok(())
        }
        "input" => {
            if args.len() != 2 {
                return Err(
                    format!("task-spec input: expected <file|->\n{TASK_SPEC_USAGE}").into(),
                );
            }
            let raw = read_input(&args[1])?;
            match bridge_core::task_spec::validate_input(&raw) {
                Ok(spec) => {
                    let body = bridge_core::task_spec::body(&spec);
                    print!("{body}");
                    if !body.ends_with('\n') {
                        println!();
                    }
                    let keys: Vec<String> = bridge_core::task_spec::fields(&spec)
                        .into_iter()
                        .map(|(key, _)| key)
                        .collect();
                    println!("fields: {}", keys.join(", "));
                    Ok(())
                }
                Err(e) => {
                    eprintln!("{}", e.client_message());
                    Err(e.into())
                }
            }
        }
        other => Err(format!("task-spec: unknown subcommand {other:?}\n{TASK_SPEC_USAGE}").into()),
    }
}

fn provider_effect_key_cmd(args: &[String]) -> Result<(), BoxError> {
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "--help" | "-h"))
    {
        println!("{PROVIDER_EFFECT_KEY_USAGE}");
        return Ok(());
    }
    if args.first().map(String::as_str) != Some("create") {
        return Err(
            format!("provider-effect-key: expected `create`\n{PROVIDER_EFFECT_KEY_USAGE}").into(),
        );
    }
    let mut output: Option<std::path::PathBuf> = None;
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--out" => {
                if output.is_some() {
                    return Err(format!(
                        "provider-effect-key create: duplicate --out\n{PROVIDER_EFFECT_KEY_USAGE}"
                    )
                    .into());
                }
                index += 1;
                output = Some(
                    args.get(index)
                        .ok_or_else(|| {
                            format!(
                                "provider-effect-key create: --out needs a path\n{PROVIDER_EFFECT_KEY_USAGE}"
                            )
                        })?
                        .into(),
                );
            }
            other => {
                return Err(format!(
                    "provider-effect-key create: unknown argument {other:?}\n{PROVIDER_EFFECT_KEY_USAGE}"
                )
                .into())
            }
        }
        index += 1;
    }
    let output = output.ok_or_else(|| {
        format!("provider-effect-key create: missing --out\n{PROVIDER_EFFECT_KEY_USAGE}")
    })?;
    config::create_provider_effect_key_file(&output)?;
    println!("created provider-effect key at {}", output.display());
    Ok(())
}

type ServeHistoryStores = (
    Arc<dyn bridge_core::task_store::TaskStore>,
    Result<
        Arc<dyn bridge_core::workflow_history::WorkflowHistoryStore>,
        bridge_core::workflow_history::LedgerUnavailableReason,
    >,
);

fn open_serve_history_stores(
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

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    // R3d1 schedule-tick owns this monotonic process-entry origin. Capture it before argument/help
    // dispatch so later metadata and policy derivation can never reset the hard deadline.
    let process_entry = std::time::Instant::now();
    // Dispatch subcommands BEFORE the server path touches the filesystem.
    let raw_args: Vec<String> = std::env::args().collect();
    if raw_args
        .get(1)
        .is_some_and(|arg| arg == CODEX_ACP_ATTESTED_INTERNAL_ARG)
    {
        return attested_wrapper::run_from_args(raw_args[2..].to_vec()).await;
    }
    let sub = parse_top_subcommand(&raw_args);
    // Dispatcher-level `--help`/`-h` for the subcommands whose own parser doesn't (yet) check
    // it: see `dispatcher_help`'s doc comment for why `init` in particular needs this BEFORE
    // any per-command parsing runs.
    if let Some(usage) = dispatcher_help(&sub, &raw_args) {
        println!("{usage}");
        return Ok(());
    }
    match sub {
        TopSubcommand::RunWorkflow => return run_workflow_cmd(&raw_args[2..]).await,
        TopSubcommand::Usage => return usage::usage_cmd(&raw_args[2..]).await,
        TopSubcommand::WorkflowStats => return workflow_stats_cmd(&raw_args[2..]).await,
        TopSubcommand::RunBatch => return run_batch_cmd(&raw_args[2..]).await,
        TopSubcommand::Batch => return batch_cmd(&raw_args[2..]).await,
        TopSubcommand::Models => return models_cmd(&raw_args[2..]).await,
        TopSubcommand::Compatibility => {
            return compatibility::compatibility_cmd(&raw_args[2..], process_entry).await;
        }
        TopSubcommand::Implement => return implement_cmd(&raw_args[2..]).await,
        TopSubcommand::Merge => return merge_cmd(&raw_args[2..]).await,
        TopSubcommand::Containers => return containers_cmd(&raw_args[2..]),
        TopSubcommand::Storage => return storage_cmd(&raw_args[2..]),
        TopSubcommand::Submit => return submit_cmd(&raw_args[2..]).await,
        TopSubcommand::Task => return task_cmd(&raw_args[2..]).await,
        TopSubcommand::Session => return session_cmd(&raw_args[2..]).await,
        TopSubcommand::Init => return init_cmd(&raw_args[2..]),
        TopSubcommand::Validate => return validate_cmd(&raw_args[2..]),
        TopSubcommand::Mcp => return mcp_cmd(&raw_args[2..]).await,
        TopSubcommand::TaskSpec => return task_spec_cmd(&raw_args[2..]),
        TopSubcommand::ProviderEffectKey => return provider_effect_key_cmd(&raw_args[2..]),
        TopSubcommand::ProviderRefresh => {
            return provider_refresh::provider_refresh_cmd(&raw_args[2..]);
        }
        TopSubcommand::Prompt => return prompt_cmd(&raw_args[2..]),
        TopSubcommand::Doctor => return doctor::doctor_cmd(&raw_args[2..]),
        TopSubcommand::Smoke => return smoke::smoke_cmd(&raw_args[2..]).await,
        TopSubcommand::FallbackPlan => return fallback_plan::fallback_plan_cmd(&raw_args[2..]),
        TopSubcommand::Help => {
            println!("{TOP_USAGE}");
            return Ok(());
        }
        // `serve` (explicit) and the bare invocation fall through to the server path.
        TopSubcommand::Serve => {}
        // An unknown first token must NOT silently serve (a typo'd subcommand or flag
        // would otherwise be swallowed and the default served).
        TopSubcommand::Unknown(other) => {
            return Err(format!(
                "a2a-bridge: unknown subcommand {other:?} (expected: serve | mcp | run-workflow | usage | run-batch | batch | models | compatibility | smoke | fallback-plan | implement | merge | containers | storage | workflow-stats | submit | task | task-spec | provider-effect-key | provider-refresh | prompt | session | init | validate | doctor | help)"
            )
            .into());
        }
    }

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
                        tracing::error!(error = ?e, "registry reconcile failed");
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
            tracing::warn!(error = ?e, "turn_log rebuild skipped");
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
                    tracing::warn!(error = %e, "SIGHUP handler unavailable; model catalog will not hot-refresh");
                    return;
                }
            };
            while hup.recv().await.is_some() {
                tracing::info!("SIGHUP: re-probing model catalog");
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
                    tracing::warn!(
                        reason = error.reason.as_str(),
                        "workflow metric history rebuild skipped"
                    );
                }
            },
            Err(reason) => {
                observer.record_workflow(
                    &bridge_core::ports::WorkflowObsEvent::TelemetryUnavailable { reason: *reason },
                );
                tracing::warn!(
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
    tracing::info!(addr = %cfg.server.addr, agent = %default_label, "a2a-bridge listening");
    let http_shutdown_token = drain_shutdown.clone();
    let http_force_token = force_shutdown.clone();
    let serve_fut = std::future::IntoFuture::into_future(
        axum::serve(listener, router).with_graceful_shutdown(async move {
            tokio::select! {
                _ = http_shutdown_token.cancelled() => {
                    tracing::info!("graceful drain complete; stopping HTTP listener");
                }
                _ = http_force_token.cancelled() => {
                    tracing::warn!("forced shutdown triggered; stopping HTTP listener");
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
            tracing::warn!("HTTP graceful shutdown deadline exceeded or second signal received; forcing exit");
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
                tracing::warn!("timed out releasing warm sessions during serve shutdown");
            }
        }
        _ = force_shutdown.cancelled() => {
            tracing::warn!("second shutdown signal received during warm-session release; forcing exit");
            return Err("serve exited via forced shutdown during warm-session release".into());
        }
    }
    tracing::info!("a2a-bridge shut down cleanly");

    Ok(())
}

#[cfg(unix)]
async fn wait_shutdown_signal(sigterm: &mut Option<tokio::signal::unix::Signal>) -> &'static str {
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
async fn wait_shutdown_signal(_sigterm: &mut Option<()>) -> &'static str {
    let _ = tokio::signal::ctrl_c().await;
    "SIGINT"
}

fn spawn_serve_signal_drain(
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
        tracing::info!(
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
                tracing::warn!(
                    signal = sig,
                    "received second shutdown signal; forcing immediate exit"
                );
                force_shutdown.cancel();
            }
            _ = &mut deadline => {
                tracing::warn!("signal drain grace (30s) expired; forcing shutdown");
                force_shutdown.cancel();
            }
        }

        // Phase 2: if drain completed normally, keep listening for a second signal throughout
        // HTTP connection teardown and warm-session release.
        if drain_completed {
            let sig = wait_shutdown_signal(&mut sigterm).await;
            tracing::warn!(
                signal = sig,
                "received second shutdown signal during teardown; forcing immediate exit"
            );
            force_shutdown.cancel();
        }
    });
}

#[cfg(test)]
mod cli_tests {
    use super::*;
    use crate::turn::TurnRunner;
    use bridge_core::ports::RichEventSinkFactory as _;

    /// Supervise the real synchronous callers in a fresh process, so a regression cannot wedge
    /// the test runner and logging starts exactly as it does for a one-shot CLI.
    #[cfg(unix)]
    fn supervise_runtime_child(mode: &str, dir: &Path) -> std::process::Output {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "cli_tests::runtime_control_child", "--nocapture"])
            .env("RUNTIME_CONTROL_CHILD", mode)
            .env("RUNTIME_CONTROL_DIR", dir)
            .env_remove("RUST_LOG")
            .process_group(0)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let started = std::time::Instant::now();
        loop {
            if child.try_wait().unwrap().is_some() {
                return child.wait_with_output().unwrap();
            }
            if started.elapsed() > Duration::from_secs(38) {
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGKILL);
                }
                let _ = child.wait();
                // The runtime owns a separate process group. Settle it too on a failed test.
                if let Ok(pids) = std::fs::read_to_string(dir.join("started")) {
                    for pid in pids
                        .split_whitespace()
                        .filter_map(|p| p.parse::<i32>().ok())
                    {
                        unsafe {
                            libc::kill(-pid, libc::SIGKILL);
                        }
                    }
                }
                panic!("{mode} exceeded the supervised runtime budget");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    pub(super) fn assert_runtime_group_settled(marker: &Path) {
        let pids: Vec<i32> = std::fs::read_to_string(marker)
            .expect("runtime started")
            .split_whitespace()
            .map(|pid| pid.parse().unwrap())
            .collect();
        let leader = pids[0];
        let until = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            // A container init may defer reaping orphan zombies; they have already terminated.
            let terminated = |pid: i32| {
                let zombie =
                    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
                        stat.split_once(") ")
                            .is_some_and(|(_, rest)| rest.starts_with('Z'))
                    });
                zombie || unsafe { libc::kill(pid, 0) } != 0
            };
            #[cfg(target_os = "linux")]
            let group_settled = std::fs::read_dir("/proc")
                .unwrap()
                .filter_map(Result::ok)
                .all(|entry| {
                    let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                        return true;
                    };
                    let Some((_, rest)) = stat.rsplit_once(") ") else {
                        return true;
                    };
                    let fields: Vec<_> = rest.split_whitespace().collect();
                    fields.get(2).and_then(|id| id.parse::<i32>().ok()) != Some(leader)
                        || fields.first() == Some(&"Z")
                });
            #[cfg(not(target_os = "linux"))]
            let group_settled = unsafe { libc::kill(-leader, 0) } != 0;
            if group_settled
                && pids.iter().all(|pid| terminated(*pid))
                && unsafe { libc::kill(leader, 0) } != 0
            {
                return;
            }
            if std::time::Instant::now() >= until {
                unsafe {
                    libc::kill(-leader, libc::SIGKILL);
                    for pid in &pids {
                        libc::kill(*pid, libc::SIGKILL);
                    }
                }
                panic!("runtime group {leader} survived or its leader was not reaped: {pids:?}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn runtime_control_child() {
        let Ok(mode) = std::env::var("RUNTIME_CONTROL_CHILD") else {
            return;
        };
        bridge_observ::init_stderr();
        let dir = PathBuf::from(std::env::var_os("RUNTIME_CONTROL_DIR").unwrap());
        let runtime = dir.join("runtime").to_string_lossy().into_owned();
        if mode.contains("cleanup") {
            drop(RunEndGuard {
                runtimes: vec![runtime],
                instance_id: "test-run".into(),
            });
        } else if mode == "operator" {
            assert!(matches!(
                operator_observe_container_identity(&runtime, "exact-id"),
                OperatorIdentityObservationV1::Unknown
            ));
        } else {
            let config = dir.join("bridge.toml");
            let mut entry = cr_entry("impl", dir.to_str().unwrap());
            entry.sandbox.as_mut().unwrap().runtime = Some(runtime.clone());
            let snapshot = snap(vec![entry]);
            let owners = recovery_owners(&snapshot, &config, Some((&runtime, "verify-owner")));
            assert_eq!(owners.len(), 2);
            // The runtime fixture keys on the sorted second owner, proving A succeeds before B fails.
            std::fs::write(dir.join("second-owner"), &owners[1].1).unwrap();
            let lease = dir.join("shared.lock");
            // A real unlocked lease file is exactly what a crashed lease holder leaves behind.
            std::fs::File::create(&lease).unwrap();
            recover_orphans(&snapshot, &config, "host", Some((&runtime, "verify-owner")));
            assert!(
                !dir.join("first-container").exists(),
                "first owner must have reaped"
            );
            assert!(
                dir.join("second-container").exists(),
                "timed-out owner must survive"
            );
            assert!(
                lease.exists(),
                "failed sweep lost the shared recovery lease"
            );
            if !mode.starts_with("f169_") {
                assert_runtime_group_settled(&dir.join("started"));
            }
            std::fs::write(dir.join("healthy"), "").unwrap();
            recover_orphans(&snapshot, &config, "host", Some((&runtime, "verify-owner")));
            assert!(
                !dir.join("second-container").exists(),
                "healthy recovery must reap survivor"
            );
            assert!(
                !lease.exists(),
                "healthy recovery must remove the shared lease"
            );
        }
    }

    #[cfg(unix)]
    fn sweep_timeout_case(mode: &str) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("runtime");
        let hang = "sleep 120 & echo \"$$ $!\" > \"$root/started\"; wait";
        let body = if mode == "cleanup-inventory" {
            hang.to_string()
        } else if mode == "cleanup-removal" {
            format!("[ \"$1\" != rm ] && {{ echo exact-id; exit 0; }}\n{hang}")
        } else {
            for name in ["first-container", "second-container"] {
                std::fs::write(dir.path().join(name), "").unwrap();
            }
            // Inventories are stateful: once removed, a container is absent on the next pass.
            format!(
                r#"
if [ "$1" = rm ]; then
    if [ "$3" = second-container ] && [ ! -f "$root/healthy" ] && [ "{mode}" = recovery-removal ]; then
        {hang}
    fi
    rm -f "$root/$3"
    exit 0
fi
case "$*" in
    *"$(cat "$root/second-owner")"*) id=second-container ;;
    *) id=first-container ;;
esac
if [ "$id" = second-container ] && [ ! -f "$root/healthy" ] && [ "{mode}" = recovery-inventory ]; then
    {hang}
fi
[ ! -f "$root/$id" ] || printf '%s\thost\t%s/shared.lock\n' "$id" "$root"
exit 0
"#
            )
        };
        std::fs::write(
            &runtime,
            format!(
                "#!/bin/sh\n[ \"$#\" -eq 0 ] && exit 0\nroot='{}'\n{body}\n",
                dir.path().display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).unwrap();
        warm_up_script(&runtime);
        let out = supervise_runtime_child(mode, dir.path());
        assert!(out.status.success(), "{out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        let diagnostic = if mode.starts_with("cleanup") {
            "run-end container cleanup failed:"
        } else {
            "orphan recovery failed for owner"
        };
        assert!(
            stderr.contains(diagnostic) && stderr.contains("timed out"),
            "{out:?}"
        );
        assert!(
            stderr.contains(if mode.ends_with("inventory") {
                "ps "
            } else {
                "rm -f"
            }),
            "missing failed call: {out:?}"
        );
        assert_runtime_group_settled(&dir.path().join("started"));
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_inventory_timeout_is_visible_with_default_logging() {
        sweep_timeout_case("cleanup-inventory");
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_removal_timeout_is_visible_with_default_logging() {
        sweep_timeout_case("cleanup-removal");
    }

    #[cfg(unix)]
    #[test]
    fn recovery_inventory_timeout_preserves_shared_lease_and_reports_failure() {
        sweep_timeout_case("recovery-inventory");
    }

    #[cfg(unix)]
    #[test]
    fn recovery_removal_timeout_preserves_shared_lease_and_reports_failure() {
        sweep_timeout_case("recovery-removal");
    }

    /// Exercise the ordinary nonzero-status branch without waiting for a runtime timeout. The
    /// fixture records actual runtime calls and filesystem effects, so it guards status rejection,
    /// diagnostics, recovery lease retention, and continuation after an individual removal error.
    #[cfg(unix)]
    fn f169_sweep_failure_case(mode: &str) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("runtime");
        if mode == "f169_cleanup_removal" {
            for name in ["failed-id", "later-id"] {
                std::fs::write(dir.path().join(name), "").unwrap();
            }
        } else if mode.starts_with("f169_recovery") {
            for name in ["first-container", "second-container"] {
                std::fs::write(dir.path().join(name), "").unwrap();
            }
        }
        let body = format!(
            r#"
trace="$root/calls"
if [ "$1" = ps ]; then
    printf 'ps:%s\n' "$*" >> "$trace"
    if [ "{mode}" = f169_cleanup_inventory ]; then
        exit 7
    fi
    if [ "{mode}" = f169_cleanup_removal ]; then
        printf 'failed-id\n'
        printf 'later-id\n'
        exit 0
    fi
    case "$*" in
        *"$(cat "$root/second-owner")"*) id=second-container ;;
        *) id=first-container ;;
    esac
    if [ "$id" = second-container ] && [ ! -f "$root/healthy" ] && [ "{mode}" = f169_recovery_inventory ]; then
        exit 7
    fi
    [ ! -f "$root/$id" ] || printf '%s\thost\t%s/shared.lock\n' "$id" "$root"
    exit 0
fi
if [ "$1" = rm ]; then
    printf 'rm:%s %s %s\n' "$1" "$2" "$3" >> "$trace"
    if [ "$3" = failed-id ] && [ "{mode}" = f169_cleanup_removal ]; then
        [ "$#" -eq 3 ] && [ "$2" = -f ] || exit 97
        exit 7
    fi
    if [ "{mode}" = f169_cleanup_removal ]; then
        [ "$#" -eq 3 ] && [ "$2" = -f ] || exit 97
        case "$3" in
            failed-id|later-id) ;;
            *) exit 97 ;;
        esac
    fi
    if [ "$3" = second-container ] && [ ! -f "$root/healthy" ] && [ "{mode}" = f169_recovery_removal ]; then
        exit 7
    fi
    rm -f "$root/$3"
    exit 0
fi
exit 7
"#
        );
        std::fs::write(
            &runtime,
            format!(
                "#!/bin/sh\n[ \"$#\" -eq 0 ] && exit 0\nroot='{}'\n{body}\n",
                dir.path().display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).unwrap();
        warm_up_script(&runtime);
        let out = supervise_runtime_child(mode, dir.path());
        assert!(out.status.success(), "{out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap_or_default();
        let diagnostic = if mode.contains("cleanup") {
            "run-end container cleanup failed:"
        } else {
            "orphan recovery failed for owner"
        };
        let failed_call = match mode {
            "f169_cleanup_inventory" => "ps -aq --filter label=a2a.run=test-run".to_string(),
            "f169_cleanup_removal" => "rm -f failed-id".to_string(),
            "f169_recovery_inventory" => format!(
                "ps -a --filter label=a2a.owner={}",
                std::fs::read_to_string(dir.path().join("second-owner"))
                    .unwrap()
                    .trim()
            ),
            "f169_recovery_removal" => "rm -f second-container".to_string(),
            _ => unreachable!("unknown #169 sweep fixture mode"),
        };
        assert!(
            stderr.contains(diagnostic)
                && stderr.contains(runtime.to_string_lossy().as_ref())
                && stderr.contains(&failed_call)
                && stderr.contains("exit status: 7"),
            "nonzero runtime status must be reported with its sweep diagnostic: {out:?}"
        );
        assert!(
            calls.contains("ps:"),
            "inventory was not attempted: {calls:?}"
        );

        match mode {
            "f169_cleanup_inventory" => {
                assert!(
                    !calls.contains("rm:"),
                    "a failed cleanup inventory must not start removals: {calls:?}"
                );
            }
            "f169_cleanup_removal" => {
                assert!(
                    calls
                        == "ps:ps -aq --filter label=a2a.run=test-run\nrm:rm -f failed-id\nrm:rm -f later-id\n",
                    "cleanup must remove only the two inventory IDs in order: {calls:?}"
                );
                assert!(dir.path().join("failed-id").exists());
                assert!(!dir.path().join("later-id").exists());
            }
            "f169_recovery_inventory" | "f169_recovery_removal" => {
                assert!(
                    calls.contains("rm:rm -f first-container\n")
                        && calls.contains("rm:rm -f second-container\n"),
                    "the healthy recovery pass must remove the retained survivor: {calls:?}"
                );
            }
            _ => unreachable!("unknown #169 sweep fixture mode"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn f169_cleanup_inventory_nonzero_is_visible_and_stops_removal() {
        f169_sweep_failure_case("f169_cleanup_inventory");
    }

    #[cfg(unix)]
    #[test]
    fn f169_cleanup_removal_nonzero_continues_to_later_ids() {
        f169_sweep_failure_case("f169_cleanup_removal");
    }

    #[cfg(unix)]
    #[test]
    fn f169_recovery_inventory_nonzero_preserves_then_recovers_lease() {
        f169_sweep_failure_case("f169_recovery_inventory");
    }

    #[cfg(unix)]
    #[test]
    fn f169_recovery_removal_nonzero_preserves_then_recovers_lease() {
        f169_sweep_failure_case("f169_recovery_removal");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn clone_entry_timeout_kills_runtime_descendants_and_refuses() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("runtime");
        let marker = dir.path().join("started");
        std::fs::write(
            &runtime,
            format!(
                "#!/bin/sh\n[ \"$#\" -eq 0 ] && exit 0\nsleep 120 &\necho \"$$ $!\" > '{}'\nwait\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).unwrap();
        // The no-argument warm-up exits at once; it absorbs first-exec latency (macOS scan, ETXTBSY) so a
        // loaded full-suite run still records the marker before the deadline.
        warm_up_script(&runtime);
        let started = std::time::Instant::now();
        let error = confirm_container_filter_absent(
            runtime.to_str().unwrap(),
            "label=a2a.cwd=test",
            tokio::time::Instant::now() + Duration::from_secs(2),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("cannot query container runtime"));
        assert!(started.elapsed() < Duration::from_secs(10));
        for pid in std::fs::read_to_string(marker)
            .unwrap()
            .split_whitespace()
            .map(|p| p.parse::<i32>().unwrap())
        {
            let settled_by = std::time::Instant::now() + Duration::from_secs(2);
            let alive = loop {
                let zombie = std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
                    s.split_once(") ")
                        .is_some_and(|(_, rest)| rest.starts_with('Z'))
                });
                let alive = !zombie && unsafe { libc::kill(pid, 0) } == 0;
                if !alive || std::time::Instant::now() >= settled_by {
                    break alive;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            if alive {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
            assert!(!alive, "runtime descendant {pid} survived entry timeout");
        }
    }

    #[cfg(unix)]
    #[test]
    fn operator_identity_discarded_stderr_is_not_an_eof_dependency() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("runtime");
        let marker = dir.path().join("child");
        std::fs::write(&runtime, format!(
            "#!/bin/sh\n[ \"$#\" -eq 0 ] && exit 0\nsleep 60 >&2 &\necho $! > '{}'\nprintf 'exact-id\\t{{\"a2a.managed\":\"1\"}}\\n'\n", marker.display()
        )).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).unwrap();
        warm_up_script(&runtime);
        let started = std::time::Instant::now();
        let observation =
            operator_observe_container_identity(runtime.to_str().unwrap(), "exact-id");
        // Settle the intentionally independent helper before any assertion can unwind this test.
        let pid: i32 = std::fs::read_to_string(marker)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
        assert!(
            matches!(observation, OperatorIdentityObservationV1::Found(_)),
            "{observation:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "discarded stderr delayed identity discovery"
        );

        // A successful fast probe alone passed before runtime calls were bounded. Exercise a
        // hung client and its descendant in a supervised subprocess as well.
        let hanging_dir = tempfile::tempdir().unwrap();
        let hanging = hanging_dir.path().join("runtime");
        std::fs::write(
            &hanging,
            format!(
                "#!/bin/sh\n[ \"$#\" -eq 0 ] && exit 0\nsleep 120 &\necho \"$$ $!\" > '{}'\nwait\n",
                hanging_dir.path().join("started").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&hanging, std::fs::Permissions::from_mode(0o755)).unwrap();
        warm_up_script(&hanging);
        let out = supervise_runtime_child("operator", hanging_dir.path());
        assert!(out.status.success(), "{out:?}");
        assert_runtime_group_settled(&hanging_dir.path().join("started"));
    }

    /// Retry `operation` while it fails with `ETXTBSY`, up to 50 attempts 10 ms apart; any other
    /// outcome, or the last `ETXTBSY`, is returned unchanged. A test-only copy of `bridge-core`'s
    /// helper: a test that writes a script races every other test thread's fork, because a child
    /// forked while the write descriptor is open keeps a writable duplicate until its own exec, and
    /// the kernel refuses to exec the script meanwhile. The window closes by itself.
    fn retry_on_text_file_busy<T>(
        attempts: u32,
        pause: std::time::Duration,
        mut operation: impl FnMut() -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        let mut attempt = 1;
        loop {
            match operation() {
                Err(error)
                    if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                        && attempt < attempts =>
                {
                    attempt += 1;
                    std::thread::sleep(pause);
                }
                outcome => return outcome,
            }
        }
    }

    /// Execute a just-written script once with no arguments, retrying `ETXTBSY`, before production
    /// code under test executes it. One exec that is not refused proves no writer remains, and none
    /// can appear later: the script is never opened for writing again.
    #[cfg(unix)]
    pub(crate) fn warm_up_script(path: &Path) {
        retry_on_text_file_busy(50, std::time::Duration::from_millis(10), || {
            std::process::Command::new(path).output()
        })
        .expect("warm-up exec of the written script");
    }

    #[test]
    fn text_file_busy_retry_is_bounded_and_retries_only_etxtbsy() {
        use std::io::{Error, ErrorKind};
        let zero = std::time::Duration::ZERO;
        let mut calls = 0;
        let outcome = retry_on_text_file_busy(50, zero, || {
            calls += 1;
            if calls <= 3 {
                Err(Error::from(ErrorKind::ExecutableFileBusy))
            } else {
                Ok(calls)
            }
        });
        assert_eq!(outcome.unwrap(), 4);
        let mut calls = 0;
        let outcome: std::io::Result<()> = retry_on_text_file_busy(7, zero, || {
            calls += 1;
            Err(Error::from(ErrorKind::ExecutableFileBusy))
        });
        assert_eq!(outcome.unwrap_err().kind(), ErrorKind::ExecutableFileBusy);
        assert_eq!(calls, 7);
        let mut calls = 0;
        let outcome: std::io::Result<()> = retry_on_text_file_busy(50, zero, || {
            calls += 1;
            Err(Error::from(ErrorKind::PermissionDenied))
        });
        assert_eq!(outcome.unwrap_err().kind(), ErrorKind::PermissionDenied);
        assert_eq!(calls, 1);
    }

    #[test]
    fn implement_attempt_telemetry_forwards_its_factory_clock() {
        let telemetry = ImplementAttemptTelemetry::new("implement-clock-identity");
        assert!(Arc::ptr_eq(
            &telemetry.factory.clock(),
            &telemetry.monotonic_clock().unwrap(),
        ));
    }

    #[test]
    fn run_workflow_reporting_and_rich_sink_share_attempt_clock() {
        let timing = RunWorkflowAttemptTiming::new("offline-clock-identity");
        assert!(Arc::ptr_eq(&timing.clock, &timing.telemetry.clock()));
        assert!(Arc::ptr_eq(
            &timing.clock,
            &timing
                .rich_sink_factory()
                .monotonic_clock()
                .expect("production workflow rich sink must expose its attempt clock"),
        ));
    }

    fn write_rollout(dir: &std::path::Path, name: &str, messages: &[&str]) {
        let day = dir
            .join(".git/a2a-bridge/codex-sessions")
            .join("2026")
            .join("08")
            .join("19");
        std::fs::create_dir_all(&day).unwrap();
        let mut body =
            String::from("{\"type\":\"session_meta\",\"payload\":{\"type\":\"session_meta\"}}\n");
        for m in messages {
            body.push_str(&format!(
                "{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"agent_message\",\"message\":\"{m}\"}}}}\n"
            ));
        }
        std::fs::write(day.join(name), body).unwrap();
    }

    /// Discriminates the defect this exists for: three of implement's four terminals printed only
    /// a path, so a deliberate refusal read as a silent no-op and its stated reason was lost.
    #[test]
    fn last_agent_message_recovers_the_agents_parting_words() {
        let clone = tempfile::tempdir().unwrap();
        write_rollout(
            clone.path(),
            "rollout-a.jsonl",
            &["first thing", "blocked: file absent"],
        );

        assert_eq!(
            last_agent_message(clone.path()).as_deref(),
            Some("blocked: file absent"),
            "must return the LAST agent message, not the first"
        );
    }

    #[test]
    fn last_agent_message_prefers_the_newest_rollout() {
        let clone = tempfile::tempdir().unwrap();
        write_rollout(clone.path(), "rollout-old.jsonl", &["stale"]);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        write_rollout(clone.path(), "rollout-new.jsonl", &["current"]);

        assert_eq!(last_agent_message(clone.path()).as_deref(), Some("current"));
    }

    /// Losing a transcript must never fail a run: no rollout is a None, not a panic.
    #[test]
    fn last_agent_message_is_none_without_a_rollout() {
        let clone = tempfile::tempdir().unwrap();
        assert_eq!(last_agent_message(clone.path()), None);
        std::fs::create_dir_all(clone.path().join(".git/a2a-bridge/codex-sessions")).unwrap();
        assert_eq!(
            last_agent_message(clone.path()),
            None,
            "an empty session dir is still None"
        );
    }

    #[test]
    fn last_agent_message_truncates_a_runaway_message() {
        let clone = tempfile::tempdir().unwrap();
        let long = "x".repeat(5000);
        write_rollout(clone.path(), "rollout-long.jsonl", &[&long]);

        let got = last_agent_message(clone.path()).unwrap();
        assert!(
            got.ends_with("… [truncated]"),
            "long messages must be bounded"
        );
        assert!(got.chars().count() < 1300, "bound must actually apply");
    }

    /// The warm implement container shares ONE agent session across the edit turn and every fix turn,
    /// then is removed. Without this mount the rollout lives only at `/root/.codex/sessions` inside
    /// the container and dies with it, which is why a `made no changes` run left nothing to diagnose.
    #[test]
    fn agent_session_capture_binds_the_clone_over_the_container_codex_sessions() {
        let clone = tempfile::tempdir().unwrap();
        let cwd = bridge_core::SessionCwd::parse(&clone.path().to_string_lossy()).unwrap();
        let mut volumes = Vec::new();

        apply_agent_session_capture(&mut volumes, &cwd);

        let spec = volumes
            .iter()
            .find(|v| v.ends_with(":/root/.codex/sessions"))
            .expect("the agent session rollout must be bound out of the container");
        let host = spec.rsplit_once(':').unwrap().0;

        // Under the clone's .git/, so it survives `--rm`, is fetched at hand-off, and never dirties
        // the tree the diff is taken from.
        assert!(
            std::path::Path::new(host).starts_with(clone.path().join(".git")),
            "capture dir must live under the clone's .git/, got {host}"
        );
        assert!(
            std::path::Path::new(host).is_dir(),
            "capture dir must exist before the container starts, or docker creates it root-owned"
        );
    }

    /// Losing a transcript must never fail a dispatch.
    #[test]
    fn agent_session_capture_is_skipped_when_the_dir_cannot_be_created() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let cwd = bridge_core::SessionCwd::parse(&file.path().to_string_lossy()).unwrap();
        let mut volumes = Vec::new();

        apply_agent_session_capture(&mut volumes, &cwd);

        assert!(
            volumes.is_empty(),
            "an uncreatable capture dir must skip the mount, not panic or emit a broken spec"
        );
    }

    /// Discriminates a `storage reap` that defaults to a payload class. This command deletes; an
    /// operator who did not name what may reap must get a refusal, not an inference. Asserted BEFORE
    /// any config is read, so the refusal cannot depend on a well-formed environment.
    #[test]
    fn storage_reap_refuses_to_run_without_a_named_payload_class() {
        let e = storage_reap_cmd(&["--dry-run".to_string()])
            .expect_err("a classless reap was accepted");
        let msg = e.to_string();
        assert!(msg.contains("--build-targets"), "unexpected refusal: {msg}");
        assert!(
            msg.contains("no default payload class"),
            "the refusal does not say why: {msg}"
        );
    }

    /// Discriminates a `storage` dispatcher that silently swallows an unknown verb, and one whose
    /// help/usage still advertises `report` as the only action after `reap` landed.
    #[test]
    fn storage_dispatch_names_both_actions_and_refuses_an_unknown_one() {
        let e = storage_cmd(&["compact".to_string()]).expect_err("unknown action was accepted");
        assert!(e.to_string().contains("report | reap"), "{e}");
        let e = storage_cmd(&[]).expect_err("a bare `storage` was accepted");
        assert!(e.to_string().contains("report | reap"), "{e}");
        assert!(storage_report::STORAGE_USAGE.contains("storage reap --build-targets"));
    }

    fn operator_test_identity(id: &str) -> bridge_core::reaper::ContainerRuntimeIdentityV1 {
        bridge_core::reaper::ContainerRuntimeIdentityV1 {
            immutable_container_id: id.to_owned(),
            ownership_labels: vec![("a2a.owner".into(), "owner".into())],
        }
    }

    fn operator_test_authority(runtime: String, id: &str) -> OperatorContainerAuthorityV1 {
        OperatorContainerAuthorityV1 {
            runtime,
            identity: operator_test_identity(id),
        }
    }

    #[test]
    fn operator_container_authority_refuses_cross_runtime_ambiguity() {
        let identity = operator_test_identity("immutable-id");
        assert!(select_operator_container_authority(vec![
            (
                "docker".into(),
                OperatorIdentityObservationV1::Found(identity.clone()),
            ),
            (
                "podman".into(),
                OperatorIdentityObservationV1::Found(identity.clone()),
            ),
        ],)
        .is_none());
        assert!(select_operator_container_authority(vec![
            (
                "docker".into(),
                OperatorIdentityObservationV1::Found(identity),
            ),
            ("podman".into(), OperatorIdentityObservationV1::Unknown),
        ],)
        .is_none());
    }

    #[test]
    fn operator_container_authority_requires_full_label_identity() {
        let authority = operator_test_authority("docker".into(), "immutable-id");
        let mut changed = authority.identity.clone();
        changed
            .ownership_labels
            .push(("a2a.future".into(), "changed".into()));
        assert!(!operator_identity_matches(&authority, &changed));
        assert!(operator_identity_matches(&authority, &authority.identity));
    }

    #[cfg(unix)]
    #[test]
    fn operator_container_authority_refuses_failed_inspect() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let runtime = temp.path().join("runtime");
        let marker = temp.path().join("removed");
        std::fs::write(
            &runtime,
            format!(
                "#!/bin/sh\nif [ \"$1\" = container ] && [ \"$2\" = inspect ]; then exit 7; fi\nif [ \"$1\" = container ] && [ \"$2\" = ps ]; then printf 'immutable-id\\tstable-name\\n'; exit 0; fi\nif [ \"$1\" = rm ]; then printf called > '{}'; fi\n",
                marker.display()
            ),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&runtime).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&runtime, permissions).unwrap();
        warm_up_script(&runtime);

        let authority =
            operator_test_authority(runtime.to_string_lossy().into_owned(), "immutable-id");
        assert!(!operator_remove_container(&authority));
        assert!(!marker.exists());
    }

    #[cfg(unix)]
    #[test]
    fn operator_container_authority_spares_a_recycled_name() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let runtime = temp.path().join("runtime");
        let marker = temp.path().join("removed");
        std::fs::write(
            &runtime,
            format!(
                "#!/bin/sh\nif [ \"$1\" = container ] && [ \"$2\" = inspect ]; then exit 1; fi\nif [ \"$1\" = container ] && [ \"$2\" = ps ]; then printf 'new-id\\tstable-name\\n'; exit 0; fi\nif [ \"$1\" = rm ]; then printf called > '{}'; fi\n",
                marker.display()
            ),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&runtime).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&runtime, permissions).unwrap();
        warm_up_script(&runtime);

        let authority = operator_test_authority(runtime.to_string_lossy().into_owned(), "old-id");
        assert!(!operator_remove_container(&authority));
        assert!(!marker.exists());
    }

    #[cfg(unix)]
    #[test]
    fn operator_container_authority_reports_failed_exact_id_removal() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let runtime = temp.path().join("runtime");
        let marker = temp.path().join("removal-attempted");
        std::fs::write(
            &runtime,
            format!(
                "#!/bin/sh\nif [ \"$1\" = container ] && [ \"$2\" = inspect ]; then printf 'immutable-id\\t{{\"a2a.owner\":\"owner\"}}\\n'; exit 0; fi\nif [ \"$1\" = rm ]; then printf called > '{}'; exit 9; fi\nexit 1\n",
                marker.display()
            ),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&runtime).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&runtime, permissions).unwrap();
        warm_up_script(&runtime);

        let authority =
            operator_test_authority(runtime.to_string_lossy().into_owned(), "immutable-id");
        assert!(!operator_remove_container(&authority));
        assert!(marker.exists(), "the exact-ID removal port was not invoked");
    }

    #[test]
    fn submit_failure_prefers_deepest_sanitized_cause_then_bounded_code() {
        let diagnostic = serde_json::json!({
            "message": "internal",
            "data": {
                "code": "provider.limit",
                "deepest_cause": "quota window exhausted"
            }
        });
        assert_eq!(
            submit_failure_message(&diagnostic),
            "quota window exhausted"
        );
        let code_only = serde_json::json!({
            "message": "internal",
            "data": { "code": "provider.limit" }
        });
        assert_eq!(submit_failure_message(&code_only), "provider.limit");
        assert_eq!(
            submit_failure_message(&serde_json::json!({ "message": "internal" })),
            "internal"
        );
    }

    #[test]
    fn turn_log_observer_enabled_for_traces_even_without_metrics() {
        let metrics = config::MetricsConfig {
            enabled: false,
            prometheus: false,
            turn_log: false,
        };
        let traces = config::TracesConfig {
            enabled: true,
            journal_max_bytes: 16,
            journal_max_events: 16,
            artifact_max_bytes: 16,
            max_task_turns: 2,
        };

        assert!(turn_log_observer_enabled(&metrics, &traces));
    }

    #[test]
    fn turn_log_observer_enabled_for_metrics_turn_log_without_traces() {
        let metrics = config::MetricsConfig {
            enabled: true,
            prometheus: true,
            turn_log: true,
        };
        let traces = config::TracesConfig {
            enabled: false,
            journal_max_bytes: 16,
            journal_max_events: 16,
            artifact_max_bytes: 16,
            max_task_turns: 2,
        };

        assert!(turn_log_observer_enabled(&metrics, &traces));
    }

    #[test]
    fn turn_log_observer_disabled_when_neither_surface_needs_rows() {
        let metrics = config::MetricsConfig {
            enabled: true,
            prometheus: true,
            turn_log: false,
        };
        let traces = config::TracesConfig {
            enabled: false,
            journal_max_bytes: 16,
            journal_max_events: 16,
            artifact_max_bytes: 16,
            max_task_turns: 2,
        };

        assert!(!turn_log_observer_enabled(&metrics, &traces));
    }
    #[tokio::test]
    async fn workflow_stats_get_pin_and_unpin_live_configured_history() {
        use bridge_core::workflow_history::{
            AttemptReservation, AttemptTerminal, ExecutionSurface, NodeCounts, WorkflowHistoryStore,
        };

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        let primary = SqliteStore::open_shared_history(&path).unwrap();
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let reservation = AttemptReservation {
            identity: identity.clone(),
            task_id: None,
            workflow: "code-review".into(),
            task_class: "review".into(),
            surface: ExecutionSurface::Offline,
            policy: "r2f0a".into(),
            workload_fingerprint: "shape-cli".into(),
            started_ms: 1_000,
            workload_fingerprint_complete: true,
            prompt_acceptance: "not_dispatched".into(),
            pinned: false,
        };
        primary.reserve(&reservation).await.unwrap();
        primary
            .mark_prompt_acceptance(&identity.attempt_id, "dispatch_uncertain")
            .await
            .unwrap();
        let reader = SqliteStore::open_history_read_only(&path).unwrap();
        let active = reader.attempt(&identity.attempt_id).await.unwrap().unwrap();
        assert!(active.terminal.is_none());
        assert_eq!(active.reservation.prompt_acceptance, "dispatch_uncertain");
        drop(reader);
        primary
            .terminalize(
                &identity.attempt_id,
                &AttemptTerminal {
                    completed_ms: 2_000,
                    work_ms: 800,
                    end_to_end_ms: 1_000,
                    queue_ms: 0,
                    cancellation_ms: 0,
                    cleanup_ms: 0,
                    finalization_ms: 200,
                    outcome: "interrupted".into(),
                    terminal_reason: "owner_recovery".into(),
                    producer_terminal: "unknown".into(),
                    final_message: "unknown".into(),
                    process_liveness: "unknown".into(),
                    terminal_evidence_capability: "unsupported".into(),
                    terminal_evidence_version: "none".into(),
                    terminal_evidence_source: "none".into(),
                    terminal_evidence_complete: false,
                    terminal_evidence_counts: Default::default(),
                    degraded: true,
                    prompt_acceptance: "dispatch_uncertain".into(),
                    cleanup_disposition: "complete".into(),
                    node_counts: NodeCounts {
                        completed: 1,
                        ..NodeCounts::default()
                    },
                    policy_trigger_json: None,
                    phase_durations: Vec::new(),
                    telemetry_complete: false,
                    monotonic_clock: true,
                },
            )
            .await
            .unwrap();

        let reader = SqliteStore::open_history_read_only(&path).unwrap();
        let terminal = reader
            .attempt(&identity.attempt_id)
            .await
            .unwrap()
            .unwrap()
            .terminal
            .unwrap();
        assert_eq!(terminal.outcome, "interrupted");
        assert!(terminal.degraded);
        assert!(!terminal.telemetry_complete);
        drop(reader);

        let command = |action: &str| {
            vec![
                action.to_owned(),
                identity.attempt_id.as_str().to_owned(),
                "--store".to_owned(),
                path.to_string_lossy().into_owned(),
                "--json".to_owned(),
            ]
        };
        workflow_stats_cmd(&command("get")).await.unwrap();
        workflow_stats_cmd(&command("pin")).await.unwrap();
        workflow_stats_cmd(&command("pin")).await.unwrap();
        assert!(
            primary.completed_between(0, i64::MAX).await.unwrap()[0]
                .reservation
                .pinned
        );

        workflow_stats_cmd(&command("unpin")).await.unwrap();
        assert!(
            !primary.completed_between(0, i64::MAX).await.unwrap()[0]
                .reservation
                .pinned
        );

        let invalid = vec![
            "pin".to_owned(),
            identity.attempt_id.as_str().to_owned(),
            "--store".to_owned(),
            path.to_string_lossy().into_owned(),
            "--start-ms".to_owned(),
            "1".to_owned(),
        ];
        assert_eq!(
            parse_workflow_stats_args(&invalid)
                .err()
                .unwrap()
                .to_string(),
            "workflow-stats: incompatible_flags"
        );

        let unknown = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let unknown_command = vec![
            "get".to_owned(),
            unknown.attempt_id.as_str().to_owned(),
            "--store".to_owned(),
            path.to_string_lossy().into_owned(),
            "--json".to_owned(),
        ];
        let error = workflow_stats_cmd(&unknown_command).await.unwrap_err();
        assert_eq!(error.to_string(), "workflow-stats: attempt_not_found");
    }

    #[tokio::test]
    async fn workflow_stats_get_reports_incompatible_schema_as_typed_migration() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("incompatible-history.sqlite");
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE workflow_attempt_summaries (
                     attempt_id TEXT PRIMARY KEY
                 );",
            )
            .unwrap();
        drop(connection);

        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let command = vec![
            "get".to_owned(),
            identity.attempt_id.as_str().to_owned(),
            "--store".to_owned(),
            path.to_string_lossy().into_owned(),
            "--json".to_owned(),
        ];
        let error = workflow_stats_cmd(&command).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "workflow-stats: telemetry_unavailable{reason=Migration}"
        );
    }

    #[test]
    fn workflow_stats_rejects_config_and_store_as_typed_incompatible_flags() {
        let error = parse_workflow_stats_args(&[
            "--config".to_owned(),
            "bridge.toml".to_owned(),
            "--store".to_owned(),
            "history.sqlite".to_owned(),
        ])
        .err()
        .expect("mutually exclusive selectors must be rejected");
        assert_eq!(error.to_string(), "workflow-stats: incompatible_flags");
    }

    #[test]
    fn workflow_stats_rejects_relative_store_as_typed_error() {
        let error = parse_workflow_stats_args(&[
            "--store".to_owned(),
            "reader-cwd/history.sqlite".to_owned(),
        ])
        .err()
        .expect("a direct store selector must be absolute");
        assert_eq!(error.to_string(), "workflow-stats: store_path_not_absolute");
    }

    #[tokio::test]
    async fn workflow_stats_actions_do_not_bootstrap_an_absent_platform_root() {
        if std::env::var_os("A2A_BRIDGE_TEST_STATS_NO_BOOTSTRAP").is_none() {
            let directory = tempfile::tempdir().unwrap();
            let state_root = directory.path().join("missing").join("platform-state");
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("cli_tests::workflow_stats_actions_do_not_bootstrap_an_absent_platform_root")
                .arg("--exact")
                .arg("--nocapture")
                .env_remove("HOME")
                .env_remove("XDG_STATE_HOME")
                .env("A2A_BRIDGE_STATE_DIR", &state_root)
                .env("A2A_BRIDGE_TEST_STATS_NO_BOOTSTRAP", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "workflow-stats no-bootstrap subprocess failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                !state_root.exists(),
                "workflow-stats subprocess created the absent platform root"
            );
            return;
        }

        let attempt = bridge_core::ids::AttemptIdentity::initial()
            .unwrap()
            .attempt_id
            .as_str()
            .to_owned();
        for arguments in [
            vec!["--json".to_owned()],
            vec!["get".to_owned(), attempt.clone(), "--json".to_owned()],
            vec!["pin".to_owned(), attempt.clone(), "--json".to_owned()],
            vec!["unpin".to_owned(), attempt.clone(), "--json".to_owned()],
        ] {
            let error = workflow_stats_cmd(&arguments)
                .await
                .expect_err("an absent stats allocation must refuse without bootstrap");
            assert!(
                error.to_string().contains("workflow-stats:"),
                "stats refusal lost its bounded CLI prefix: {error}"
            );
            let selected = bridge_store::sqlite::platform_history_path().unwrap();
            assert!(
                !selected.parent().unwrap().exists(),
                "stats action {arguments:?} bootstrapped the selected root"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn production_history_routes_cover_selected_and_configured_branches() {
        use bridge_core::workflow_history::LedgerUnavailableReason as R;

        const ROUTE_TEST_NAME: &str =
            "cli_tests::production_history_routes_cover_selected_and_configured_branches";

        if let Some(case) = std::env::var_os("A2A_BRIDGE_TEST_HISTORY_ROUTE_CASE") {
            let case = case.to_string_lossy();
            let config_path =
                PathBuf::from(std::env::var_os("A2A_BRIDGE_TEST_HISTORY_ROUTE_CONFIG").unwrap());
            let input_path =
                PathBuf::from(std::env::var_os("A2A_BRIDGE_TEST_HISTORY_ROUTE_INPUT").unwrap());
            let session_cwd =
                PathBuf::from(std::env::var_os("A2A_BRIDGE_TEST_HISTORY_ROUTE_CWD").unwrap());
            if case.ends_with("configured") {
                let configured = PathBuf::from(
                    std::env::var_os("A2A_BRIDGE_TEST_HISTORY_ROUTE_CONFIGURED").unwrap(),
                );
                let error = SqliteStore::open_shared_history(&configured)
                    .err()
                    .expect("an absent configured parent must refuse");
                assert_eq!(error.reason, R::ReadOnlyParent);
                assert_eq!(error.sqlite_primary_code, None);
                assert_eq!(error.sqlite_extended_code, None);
                assert!(!configured.parent().unwrap().exists());
            }
            let result = match case.as_ref() {
                "offline-selected" | "offline-configured" => {
                    run_workflow_cmd(&[
                        "probe".into(),
                        "--input".into(),
                        input_path.to_string_lossy().into_owned(),
                        "--session-cwd".into(),
                        session_cwd.to_string_lossy().into_owned(),
                        "--config".into(),
                        config_path.to_string_lossy().into_owned(),
                    ])
                    .await
                }
                "smoke-selected" | "smoke-configured" => {
                    crate::smoke::smoke_cmd(&[
                        "--agent".into(),
                        "api".into(),
                        "--config".into(),
                        config_path.to_string_lossy().into_owned(),
                        "--session-cwd".into(),
                        session_cwd.to_string_lossy().into_owned(),
                        "--timeout-secs".into(),
                        "5".into(),
                        "--acknowledge-billable".into(),
                        "--out".into(),
                        session_cwd
                            .join("smoke.json")
                            .to_string_lossy()
                            .into_owned(),
                    ])
                    .await
                }
                "mcp-selected" | "mcp-configured" => {
                    std::env::remove_var(bridge_core::mcp::MANAGED_MCP_CALL_DEPTH_ENV);
                    mcp_cmd(&[
                        "--config".into(),
                        config_path.to_string_lossy().into_owned(),
                    ])
                    .await
                }
                "serve-selected" | "serve-configured" => {
                    let raw = std::fs::read_to_string(&config_path).unwrap();
                    let cfg = RegistryConfig::parse(&raw).unwrap();
                    open_serve_history_stores(&cfg, config_path.parent().unwrap()).map(|_| ())
                }
                other => panic!("unknown history route case {other}"),
            };
            panic!("history route witness failed to stop {case}: {result:?}");
        }

        fn wait_bounded(child: std::process::Child) -> std::process::Output {
            let pid = child.id();
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            std::thread::spawn(move || {
                let _ = tx.send(child.wait_with_output());
            });
            match rx.recv_timeout(std::time::Duration::from_secs(15)) {
                Ok(output) => output.unwrap(),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    unsafe {
                        libc::kill(pid as libc::pid_t, libc::SIGKILL);
                    }
                    rx.recv_timeout(std::time::Duration::from_secs(5))
                        .expect("killed route child was not reaped")
                        .expect("wait for killed route child")
                }
                Err(error) => panic!("route child waiter failed: {error}"),
            }
        }

        for (surface, expected_selected, expected_configured) in [
            (
                "offline",
                "Offline -> SelectedConcurrent\n",
                "Offline -> ConfiguredShared\n",
            ),
            (
                "smoke",
                "Smoke -> SelectedConcurrent\n",
                "Smoke -> ConfiguredShared\n",
            ),
            (
                "mcp",
                "Mcp -> SelectedLifetime\n",
                "Mcp -> ConfiguredShared\n",
            ),
            (
                "serve",
                "Serve -> SelectedLifetime\n",
                "Serve -> ConfiguredShared\n",
            ),
        ] {
            for (kind, expected) in [
                ("selected", expected_selected),
                ("configured", expected_configured),
            ] {
                let directory = tempfile::tempdir().unwrap();
                let home = directory.path().join("home");
                let xdg_state_home = directory.path().join("xdg-state");
                let state_root = directory.path().join("platform").join("missing-state");
                let lease_root = directory.path().join("leases");
                let temp_root = directory.path().join("tmp");
                let configured_path = directory
                    .path()
                    .join("configured")
                    .join("missing-parent")
                    .join("history.sqlite");
                let config_path = directory.path().join("a2a-bridge.toml");
                let prompt_path = directory.path().join("prompt.md");
                let input_path = directory.path().join("input.md");
                let witness_path = directory.path().join("route.txt");
                let session_cwd = directory.path().join("cwd");
                std::fs::create_dir(&session_cwd).unwrap();
                std::fs::create_dir(&temp_root).unwrap();
                std::fs::write(&prompt_path, "{{input}}\nReply exactly PONG.\n").unwrap();
                std::fs::write(&input_path, "---\ntask-type: freeform\n---\nroute probe\n")
                    .unwrap();
                let store = if kind == "configured" {
                    format!("\n[store]\npath = {:?}\n", configured_path)
                } else {
                    String::new()
                };
                let config = format!(
                    r#"default = "api"

[registry]
allowed_cmds = []

[server]
addr = "127.0.0.1:0"
{store}
[[agents]]
id = "api"
kind = "api"
base_url = "http://127.0.0.1:9/v1"
api_key_env = "A2A_BRIDGE_ROUTE_API_KEY"
model = "route-model"

[[workflows]]
id = "probe"
[[workflows.nodes]]
id = "node"
agent = "api"
prompt_file = {:?}
inputs = []
"#,
                    prompt_path
                );
                std::fs::write(&config_path, config).unwrap();

                let case = format!("{surface}-{kind}");
                let mut command = std::process::Command::new(std::env::current_exe().unwrap());
                command
                    .arg(ROUTE_TEST_NAME)
                    .arg("--exact")
                    .arg("--nocapture")
                    .env("HOME", &home)
                    .env("XDG_STATE_HOME", &xdg_state_home)
                    .env("TMPDIR", &temp_root)
                    .env("A2A_BRIDGE_STATE_DIR", &state_root)
                    .env("A2A_LEASE_DIR", &lease_root)
                    .env("A2A_BRIDGE_ROUTE_API_KEY", "private-test-value")
                    .env("A2A_BRIDGE_TEST_HISTORY_ROUTE_CASE", &case)
                    .env("A2A_BRIDGE_TEST_HISTORY_ROUTE_CONFIG", &config_path)
                    .env("A2A_BRIDGE_TEST_HISTORY_ROUTE_INPUT", &input_path)
                    .env("A2A_BRIDGE_TEST_HISTORY_ROUTE_CWD", &session_cwd)
                    .env("A2A_BRIDGE_TEST_HISTORY_ROUTE_CONFIGURED", &configured_path)
                    .env("A2A_BRIDGE_TEST_HISTORY_ROUTE_WITNESS", &witness_path)
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                let output = wait_bounded(command.spawn().unwrap());
                assert!(
                    output.status.success(),
                    "route child {case} failed:\nstdout:\n{}\nstderr:\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(std::fs::read_to_string(&witness_path).unwrap(), expected);
                assert!(!home.exists(), "{case} unexpectedly wrote below HOME");
                assert!(
                    !xdg_state_home.exists(),
                    "{case} unexpectedly wrote below XDG_STATE_HOME"
                );
                if surface == "mcp" {
                    assert!(std::fs::read_dir(&lease_root).unwrap().next().is_some());
                }
                if kind == "selected" {
                    assert!(
                        state_root.join("workflow-history.sqlite").is_file(),
                        "{case} did not really open the selected database"
                    );
                    assert!(!configured_path.parent().unwrap().exists());
                } else {
                    assert!(!configured_path.parent().unwrap().exists());
                    assert!(
                        !state_root.exists(),
                        "{case} fell back to the selected platform root"
                    );
                }
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn offline_full_auto_vacuum_refuses_before_provider_effect() {
        use std::sync::atomic::{AtomicBool, Ordering};

        const TEST_NAME: &str =
            "cli_tests::offline_full_auto_vacuum_refuses_before_provider_effect";

        if std::env::var_os("A2A_BRIDGE_TEST_OFFLINE_FULL_VACUUM_CHILD").is_some() {
            let config = PathBuf::from(
                std::env::var_os("A2A_BRIDGE_TEST_OFFLINE_FULL_VACUUM_CONFIG").unwrap(),
            );
            let input = PathBuf::from(
                std::env::var_os("A2A_BRIDGE_TEST_OFFLINE_FULL_VACUUM_INPUT").unwrap(),
            );
            let session_cwd =
                PathBuf::from(std::env::var_os("A2A_BRIDGE_TEST_OFFLINE_FULL_VACUUM_CWD").unwrap());
            let error = run_workflow_cmd(&[
                "probe".into(),
                "--input".into(),
                input.to_string_lossy().into_owned(),
                "--session-cwd".into(),
                session_cwd.to_string_lossy().into_owned(),
                "--config".into(),
                config.to_string_lossy().into_owned(),
            ])
            .await
            .expect_err("unsupported configured history must fail closed");
            assert_eq!(
                error.to_string(),
                "run-workflow: history admission failed closed (unsupported_configuration)"
            );
            return;
        }

        fn wait_bounded(child: std::process::Child) -> std::process::Output {
            let pid = child.id();
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            std::thread::spawn(move || {
                let _ = tx.send(child.wait_with_output());
            });
            match rx.recv_timeout(std::time::Duration::from_secs(15)) {
                Ok(output) => output.unwrap(),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    unsafe {
                        libc::kill(pid as libc::pid_t, libc::SIGKILL);
                    }
                    rx.recv_timeout(std::time::Duration::from_secs(5))
                        .expect("killed offline child was not reaped")
                        .expect("wait for killed offline child")
                }
                Err(error) => panic!("offline child waiter failed: {error}"),
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let history_path = directory.path().join("full-auto-vacuum.sqlite");
        {
            let connection = rusqlite::Connection::open(&history_path).unwrap();
            connection
                .execute_batch(
                    "PRAGMA auto_vacuum=FULL;
                     VACUUM;
                     CREATE TABLE unrelated_primary(id INTEGER PRIMARY KEY, payload BLOB);
                     INSERT INTO unrelated_primary(payload) VALUES(zeroblob(8192));",
                )
                .unwrap();
            assert_eq!(
                connection
                    .query_row("PRAGMA auto_vacuum", [], |row| row.get::<_, i64>(0))
                    .unwrap(),
                1,
            );
        }
        let before = std::fs::read(&history_path).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let provider_addr = listener.local_addr().unwrap();
        let provider_seen = std::sync::Arc::new(AtomicBool::new(false));
        let provider_stop = std::sync::Arc::new(AtomicBool::new(false));
        let thread_seen = std::sync::Arc::clone(&provider_seen);
        let thread_stop = std::sync::Arc::clone(&provider_stop);
        let provider = std::thread::spawn(move || {
            use std::io::{Read as _, Write as _};

            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        thread_seen.store(true, Ordering::SeqCst);
                        stream
                            .set_read_timeout(Some(std::time::Duration::from_secs(1)))
                            .unwrap();
                        let mut request = [0_u8; 1024];
                        let _ = stream.read(&mut request);
                        let _ = stream.write_all(
                            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(error) => panic!("fake provider listener failed: {error}"),
                }
            }
        });

        let config_path = directory.path().join("a2a-bridge.toml");
        let prompt_path = directory.path().join("prompt.md");
        let input_path = directory.path().join("input.md");
        let session_cwd = directory.path().join("cwd");
        let home = directory.path().join("home");
        let state_root = directory.path().join("state");
        let lease_root = directory.path().join("leases");
        let temp_root = directory.path().join("tmp");
        std::fs::create_dir(&session_cwd).unwrap();
        std::fs::create_dir(&temp_root).unwrap();
        std::fs::write(&prompt_path, "{{input}}\nReply exactly PONG.\n").unwrap();
        std::fs::write(
            &input_path,
            "---\ntask-type: freeform\n---\noffline probe\n",
        )
        .unwrap();
        std::fs::write(
            &config_path,
            format!(
                r#"default = "api"

[registry]
allowed_cmds = []

[server]
addr = "127.0.0.1:0"

[store]
path = {:?}

[[agents]]
id = "api"
kind = "api"
base_url = "http://{provider_addr}/v1"
api_key_env = "A2A_BRIDGE_TEST_OFFLINE_FULL_VACUUM_API_KEY"
model = "test-model"

[[workflows]]
id = "probe"
[[workflows.nodes]]
id = "node"
agent = "api"
prompt_file = {:?}
inputs = []
"#,
                history_path, prompt_path
            ),
        )
        .unwrap();

        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .arg(TEST_NAME)
            .arg("--exact")
            .arg("--nocapture")
            .env("HOME", &home)
            .env("TMPDIR", &temp_root)
            .env("A2A_BRIDGE_STATE_DIR", &state_root)
            .env("A2A_LEASE_DIR", &lease_root)
            .env(
                "A2A_BRIDGE_TEST_OFFLINE_FULL_VACUUM_API_KEY",
                "private-test-value",
            )
            .env("A2A_BRIDGE_TEST_OFFLINE_FULL_VACUUM_CHILD", "1")
            .env("A2A_BRIDGE_TEST_OFFLINE_FULL_VACUUM_CONFIG", &config_path)
            .env("A2A_BRIDGE_TEST_OFFLINE_FULL_VACUUM_INPUT", &input_path)
            .env("A2A_BRIDGE_TEST_OFFLINE_FULL_VACUUM_CWD", &session_cwd)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let output = wait_bounded(command.spawn().unwrap());
        provider_stop.store(true, Ordering::SeqCst);
        provider.join().unwrap();

        assert_eq!(
            std::fs::read(&history_path).unwrap(),
            before,
            "offline refusal changed configured database bytes"
        );
        assert!(
            !provider_seen.load(Ordering::SeqCst),
            "unsupported history reached the provider endpoint"
        );
        assert!(
            output.status.success(),
            "offline refusal child failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn workflow_stats_resolves_relative_store_from_canonical_config_owner() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let owner = directory.path().join("owner");
        let alias = directory.path().join("alias");
        std::fs::create_dir_all(&owner).unwrap();
        std::fs::create_dir_all(&alias).unwrap();
        let config = owner.join("bridge.toml");
        std::fs::write(
            &config,
            "default = \"api\"\n\
             [[agents]]\n\
             id = \"api\"\n\
             kind = \"api\"\n\
             [server]\n\
             [store]\n\
             path = \"ledger/history.sqlite\"\n",
        )
        .unwrap();
        let linked_config = alias.join("bridge.toml");
        symlink(&config, &linked_config).unwrap();
        let canonical_owner = config.canonicalize().unwrap().parent().unwrap().to_owned();
        let parsed = parse_workflow_stats_args(&[
            "--config".to_owned(),
            linked_config.to_string_lossy().into_owned(),
        ])
        .unwrap();

        assert_eq!(
            workflow_stats_path(&parsed).unwrap(),
            (
                canonical_owner.join("ledger/history.sqlite"),
                Some(bridge_store::sqlite::HistoryAllocationKind::Configured),
            )
        );
    }

    /// B2 (T-B1): `run_blocking` must run its closure OFF the runtime worker. On a current-thread
    /// runtime (the `#[tokio::test]` default), a ticker on the single worker can only advance while
    /// the blocking closure sleeps IF that closure is on the blocking pool; if it ran inline it would
    /// stall the worker and the ticker couldn't tick. Direct proof the offload removes the block.
    #[tokio::test]
    async fn run_blocking_offloads_off_the_runtime_worker() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let ticks = Arc::new(AtomicUsize::new(0));
        let ticks_c = Arc::clone(&ticks);
        let ticker = tokio::spawn(async move {
            for _ in 0..40 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                ticks_c.fetch_add(1, Ordering::SeqCst);
            }
        });
        // Block a thread for ~100ms; the current-thread worker is free to run the ticker only if this
        // is on the blocking pool.
        run_blocking(|| std::thread::sleep(std::time::Duration::from_millis(100))).await;
        let during = ticks.load(Ordering::SeqCst);
        assert!(
            during >= 3,
            "ticker must advance while run_blocking's closure sleeps on the blocking pool; got {during}"
        );
        ticker.abort();
    }

    #[tokio::test]
    async fn drain_turn_outcomes() {
        use bridge_core::ports::{BackendStream, Update};
        let done = |sr: &str| {
            Ok(Update::Done {
                stop_reason: sr.into(),
                prefix_attestation: Default::default(),
            })
        };
        // end_turn → complete
        let s: BackendStream = Box::pin(tokio_stream::iter(vec![done("end_turn")]));
        assert_eq!(
            turn::drain_turn(s).await,
            turn::TurnOutcome {
                completed: true,
                last_err: None,
            }
        );
        // cancelled → incomplete
        let s: BackendStream = Box::pin(tokio_stream::iter(vec![done("cancelled")]));
        assert_eq!(
            turn::drain_turn(s).await,
            turn::TurnOutcome {
                completed: false,
                last_err: None,
            }
        );
        // clean end without Done → incomplete (the executor-divergence guard)
        let s: BackendStream = Box::pin(tokio_stream::iter(Vec::<
            Result<Update, bridge_core::error::BridgeError>,
        >::new()));
        assert_eq!(
            turn::drain_turn(s).await,
            turn::TurnOutcome {
                completed: false,
                last_err: None,
            }
        );
        // stream error → incomplete, with the last pre-completion error preserved
        let crashed = bridge_core::error::BridgeError::agent_crashed("x");
        let s: BackendStream = Box::pin(tokio_stream::iter(vec![Err(crashed.clone())]));
        assert_eq!(
            turn::drain_turn(s).await,
            turn::TurnOutcome {
                completed: false,
                last_err: Some(crashed),
            }
        );
        // multiple pre-completion errors → the last one wins
        let first = bridge_core::error::BridgeError::agent_crashed("first");
        let last = bridge_core::error::BridgeError::AgentOverloaded;
        let s: BackendStream = Box::pin(tokio_stream::iter(vec![
            Err(first),
            Err(last.clone()),
            done("cancelled"),
        ]));
        assert_eq!(
            turn::drain_turn(s).await,
            turn::TurnOutcome {
                completed: false,
                last_err: Some(last),
            }
        );
        // Done then a trailing teardown Err → STILL complete (completion latches)
        let s: BackendStream = Box::pin(tokio_stream::iter(vec![
            done("end_turn"),
            Err(bridge_core::error::BridgeError::agent_crashed("teardown")),
        ]));
        assert_eq!(
            turn::drain_turn(s).await,
            turn::TurnOutcome {
                completed: true,
                last_err: None,
            }
        );
        // Pre-completion error remains observable even if the turn later completes.
        let pre_done = bridge_core::error::BridgeError::agent_crashed("before-done");
        let s: BackendStream = Box::pin(tokio_stream::iter(vec![
            Err(pre_done.clone()),
            done("end_turn"),
            Err(bridge_core::error::BridgeError::agent_crashed("teardown")),
        ]));
        assert_eq!(
            turn::drain_turn(s).await,
            turn::TurnOutcome {
                completed: true,
                last_err: Some(pre_done),
            }
        );
    }

    #[test]
    fn make_policy_selects_defer_and_timeout_default() {
        let cfg = RegistryConfig::parse(
            "default=\"k\"\n[[agents]]\nid=\"k\"\ncmd=\"k\"\n[server]\npermission_policy=\"defer\"\npermission_timeout_ms=5000\n",
        )
        .unwrap();
        assert!(matches!(
            make_policy(&cfg.server).interactive_decide(
                &bridge_core::domain::PermissionRequest::interactive(),
                &bridge_core::domain::SessionContext::test(),
            ),
            bridge_core::ports::PolicyOutcome::Defer
        ));
        assert_eq!(permission_timeout_ms(&cfg.server), 5000);

        let cfg =
            RegistryConfig::parse("default=\"k\"\n[[agents]]\nid=\"k\"\ncmd=\"k\"\n[server]\n")
                .unwrap();
        assert!(matches!(
            make_policy(&cfg.server).interactive_decide(
                &bridge_core::domain::PermissionRequest::read(),
                &bridge_core::domain::SessionContext::test(),
            ),
            bridge_core::ports::PolicyOutcome::Decide(Ok(
                bridge_core::domain::PermissionDecision::Approve
            ))
        ));
        assert_eq!(permission_timeout_ms(&cfg.server), 120_000);
    }

    #[test]
    fn session_inject_parser_builds_append_payload() {
        let path =
            std::env::temp_dir().join(format!("a2a-bridge-inject-{}.txt", std::process::id()));
        std::fs::write(&path, "queued text").unwrap();
        let args = vec![
            "inject".to_string(),
            "ctx-cli".to_string(),
            "--input".to_string(),
            path.to_string_lossy().to_string(),
            "--append".to_string(),
            "--dedupe".to_string(),
            "k1".to_string(),
        ];

        let (method, params) = build_session_rpc(&args).unwrap();

        let _ = std::fs::remove_file(&path);
        assert_eq!(method, "SessionInject");
        assert_eq!(params["contextId"], "ctx-cli");
        assert_eq!(params["text"], "queued text");
        assert_eq!(params["mode"], "append_next_turn");
        assert_eq!(params["dedupeKey"], "k1");
    }

    #[test]
    fn session_permit_parser_builds_approve_payload() {
        let args = vec![
            "permit".to_string(),
            "req-cli".to_string(),
            "--context".to_string(),
            "ctx-cli".to_string(),
            "--generation".to_string(),
            "4".to_string(),
            "--op".to_string(),
            "turn-4".to_string(),
            "--approve".to_string(),
            "--option".to_string(),
            "approved".to_string(),
        ];

        let (method, params) = build_session_rpc(&args).unwrap();

        assert_eq!(method, "SessionPermit");
        assert_eq!(params["contextId"], "ctx-cli");
        assert_eq!(params["generation"], 4);
        assert_eq!(params["op"], "turn-4");
        assert_eq!(params["requestId"], "req-cli");
        assert_eq!(
            params["decision"],
            serde_json::json!({ "decision": "approve", "optionId": "approved" })
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn production_capture_failures_settle_custody_and_publish_abort() {
        for mode in ["terminal_error", "usage_write_fail"] {
            let f = implement_accounting_support::Fixture::new(3);
            std::fs::write(f.dir.path().join("mode"), mode).unwrap();
            let result = implement_cmd(&[
                "--input".into(),
                f.dir.path().join("task.md").to_str().unwrap().into(),
                "--repo".into(),
                f.dir.path().join("source").to_str().unwrap().into(),
                "--config".into(),
                f.config.to_str().unwrap().into(),
                "--lang".into(),
                "none".into(),
            ])
            .await;
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("workflow did not complete"));
            let ck = implement_resume::load_checkpoint(&f.clone_path()).unwrap();
            assert_eq!(ck.phase, implement_resume::ImplementPhase::Abort);
            let custody = implement_resume::load_custody(&f.clone_path()).unwrap();
            assert!(
                custody
                    .as_ref()
                    .and_then(|c| c.last_error.as_deref())
                    .is_none(),
                "{custody:?}"
            );
            assert_eq!(f.prompts().len(), usize::from(mode == "usage_write_fail"));
            let rows = f.rows();
            assert_eq!(rows.len(), 1);
            assert!(rows[0].dispatched && !rows[0].finalized);
            let archive = f
                .dir
                .path()
                .join("evidence")
                .join(bridge_controller::evidence::repo_key(&ck.source_repo).unwrap())
                .join(format!("{}.tar.gz", ck.task_id));
            let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(
                std::fs::File::open(archive).unwrap(),
            ));
            let entry = archive
                .entries()
                .unwrap()
                .map(|entry| entry.unwrap())
                .find(|entry| entry.path().unwrap().as_ref() == Path::new("manifest.json"))
                .unwrap();
            let manifest: bridge_controller::evidence::Manifest =
                serde_json::from_reader(entry).unwrap();
            assert_eq!(manifest.terminal_phase, "abort");
            assert_eq!(manifest.task_id, ck.task_id);
            assert!(manifest.included.iter().any(|item| item.kind == "spec"));
        }
    }

    #[tokio::test]
    async fn implement_review_drain_preserves_composite_failures() {
        use bridge_workflow::executor::{WorkflowEvent, WorkflowOutcome};
        let telemetry = ImplementAttemptTelemetry::new("review-failure");
        let mut failure =
            bridge_core::translator::AccountingFailureV1::from(BridgeError::ModelNotAvailable);
        failure.persistence = Some(BridgeError::StoreFailure);
        let stream = Box::pin(futures::stream::iter([
            Err(failure.clone()),
            Ok(WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Completed,
                output: "payload".into(),
            }),
        ]));
        let (completed, output, _) = drain_review(stream, telemetry.as_ref()).await;
        assert!(!completed);
        assert_eq!(output, "payload");
        assert_eq!(
            *telemetry.accounting_failures.lock().unwrap(),
            vec![failure]
        );
    }

    struct AccountingImplementBackend {
        mode: u8,
        prompts: std::sync::atomic::AtomicUsize,
    }
    #[async_trait::async_trait]
    impl bridge_core::ports::AgentBackend for AccountingImplementBackend {
        async fn prompt(
            &self,
            _: &bridge_core::ids::SessionId,
            _: Vec<bridge_core::domain::Part>,
        ) -> Result<bridge_core::ports::BackendStream, BridgeError> {
            self.prompts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match self.mode {
                0 => Err(BridgeError::AgentOverloaded),
                1 => Err(BridgeError::ModelNotAvailable),
                _ => Ok(Box::pin(futures::stream::iter([Ok(
                    bridge_core::ports::Update::done("end_turn"),
                )]))),
            }
        }
        async fn cancel(&self, _: &bridge_core::ids::SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
        async fn retire(&self) -> Result<(), BridgeError> {
            Ok(())
        }
        fn resource_flight_v1(
            &self,
        ) -> Result<bridge_core::ports::BackendResourceFlightV1, BridgeError> {
            Ok(bridge_core::ports::BackendResourceFlightV1::LegacyV2)
        }
        async fn set_host_custody(&self, _: bool) -> Result<(), BridgeError> {
            if self.mode == 2 {
                Err(BridgeError::PermissionDenied)
            } else {
                Ok(())
            }
        }
    }
    #[async_trait::async_trait]
    impl resilient::WarmRebuild for AccountingImplementBackend {
        async fn rebuild(&self) -> Result<Arc<dyn bridge_core::ports::AgentBackend>, BridgeError> {
            Ok(Arc::new(Self {
                mode: 3,
                prompts: Default::default(),
            }))
        }
    }

    #[tokio::test]
    async fn production_implement_accounting_keeps_typed_failures_and_rebuild_roles() {
        for mode in 0..4 {
            let (root, source, clone, config) = custody_fixture();
            let provider = implement_accounting_support::Fixture::new(3);
            let cfg = RegistryConfig::parse(&format!(
                "default='writer'\nallowed_cwd_root={0:?}\n[store]\npath='usage.sqlite'\n[[agents]]\nid='writer'\nkind='container_rw'\ncmd='fixture'\nmodel='good'\neffort='high'\nmode='write'\n[agents.sandbox]\nruntime={1:?}\nimage='fixture'\nmount={0:?}\naccess='rw'\negress='open'\n[[workflows]]\nid='edit'\n[[workflows.nodes]]\nid='edit'\nagent='writer'\nprompt_text='EDIT'\ninputs=[]\n[server]\n", root.path().to_str().unwrap(), provider.dir.path().join("runtime").to_str().unwrap()
            )).unwrap();
            let graph = cfg
                .load_workflows(root.path())
                .unwrap()
                .into_values()
                .next()
                .unwrap();
            let telemetry = ImplementAttemptTelemetry::admit(
                "fixture",
                cfg.billing_provider_v1().unwrap(),
                cfg.store.as_ref().map(|store| store.path.as_str()),
                root.path(),
                &clone,
            )
            .unwrap();
            let snapshot = cfg.into_snapshot().unwrap();
            let run = bridge_core::run_identity::RunHandle {
                instance_id: "fixture".into(),
                host: "fixture".into(),
                lease: "/unused".into(),
                start: "0".into(),
            };
            let cwd = bridge_core::SessionCwd::parse(clone.to_str().unwrap()).unwrap();
            let warm = build_warm_impl(
                &graph,
                None,
                &snapshot,
                &config,
                &run,
                Arc::new(AutoPolicy),
                &cwd,
                "fixture",
                None,
                None,
                None,
                &source,
                telemetry.as_ref(),
                "implement_edit",
            )
            .await
            .unwrap();
            warm.warm.retire().await.unwrap();
            if mode == 3 {
                std::fs::write(provider.dir.path().join("mode"), "replacement_reject").unwrap();
            }
            let backend = Arc::new(AccountingImplementBackend {
                mode: if mode == 3 { 0 } else { mode },
                prompts: Default::default(),
            });
            let runner = resilient::ResilientWarm::new(
                backend.clone(),
                warm.rebuild.clone(),
                warm.session_spec,
                1,
                Arc::new(|| Ok(())),
            );
            assert_eq!(
                run_direct_implement_turn(
                    &runner,
                    &warm.impl_session,
                    vec![bridge_core::domain::Part {
                        text: "EDIT".into()
                    }],
                    telemetry.as_ref()
                )
                .await,
                mode == 0
            );
            let failures = telemetry.accounting_failures.lock().unwrap().clone();
            assert_eq!(
                failures[0].original,
                match mode {
                    0 | 3 => BridgeError::AgentOverloaded,
                    1 => BridgeError::ModelNotAvailable,
                    _ => BridgeError::PermissionDenied,
                }
            );
            assert!(failures[0].persistence.is_none());
            if mode == 3 {
                assert_eq!(failures.len(), 2);
                let BridgeError::AgentFailure { diagnostic } = &failures[1].original else {
                    panic!("replacement setup lost its typed failure");
                };
                assert_eq!(
                    diagnostic.failed_phase(),
                    bridge_core::diagnostics::DiagnosticPhase::ConfigApply
                );
                assert!(!diagnostic.prompt_may_have_been_accepted());
                assert!(failures[1].persistence.is_none());
            }
            assert_eq!(
                backend.prompts.load(std::sync::atomic::Ordering::SeqCst),
                usize::from(mode != 2)
            );
            runner.retire().await.unwrap();
            let store =
                rusqlite::Connection::open(root.path().join("usage.sqlite.usage-v1.sqlite"))
                    .unwrap();
            let rows: Vec<bridge_core::accounting::UsageAttemptV1> = store
                .prepare("SELECT record_json FROM usage_attempts_v1 ORDER BY rowid")
                .unwrap()
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .map(|row| serde_json::from_str(&row.unwrap()).unwrap())
                .collect();
            assert_eq!(rows.len(), if mode == 0 || mode == 3 { 2 } else { 1 });
            assert_eq!(rows[0].dispatched, mode != 2);
            assert_eq!(rows[0].finalized, mode == 2);
            if mode == 0 || mode == 3 {
                assert_eq!(provider.setups().len(), 1);
                assert_ne!(rows[0].id, rows[1].id);
                assert_eq!(rows[1].attribution.attempt_kind, "implement_edit_rebuild");
                assert!(rows[1].dispatched);
                assert_eq!(rows[1].finalized, mode == 0);
            }
        }
    }

    struct FakeTurnRunner {
        completed: bool,
        seen: std::sync::Mutex<Vec<(String, Vec<String>)>>,
    }

    #[async_trait::async_trait]
    impl turn::TurnRunner for FakeTurnRunner {
        async fn run_turn(
            &self,
            session: &bridge_core::ids::SessionId,
            parts: Vec<bridge_core::domain::Part>,
        ) -> bool {
            self.seen.lock().unwrap().push((
                session.as_str().to_string(),
                parts.into_iter().map(|p| p.text).collect(),
            ));
            self.completed
        }
    }

    #[tokio::test]
    async fn turn_runner_fake() {
        let runner = FakeTurnRunner {
            completed: true,
            seen: std::sync::Mutex::new(Vec::new()),
        };
        let session = bridge_core::ids::SessionId::parse("implement-test").unwrap();

        assert!(
            runner
                .run_turn(
                    &session,
                    vec![bridge_core::domain::Part {
                        text: "hello".into()
                    }]
                )
                .await
        );
        assert_eq!(
            runner.seen.lock().unwrap().as_slice(),
            &[("implement-test".to_string(), vec!["hello".to_string()])]
        );
    }

    struct ObservedOnlyTurnRunner {
        completed: bool,
        observed: std::sync::atomic::AtomicUsize,
        seen: std::sync::Mutex<Vec<(String, Vec<String>)>>,
    }

    #[async_trait::async_trait]
    impl turn::TurnRunner for ObservedOnlyTurnRunner {
        async fn run_turn(
            &self,
            _session: &bridge_core::ids::SessionId,
            _parts: Vec<bridge_core::domain::Part>,
        ) -> bool {
            panic!("production implement turns must use run_turn_observed")
        }

        async fn run_turn_observed(
            &self,
            session: &bridge_core::ids::SessionId,
            parts: Vec<bridge_core::domain::Part>,
            _observer: Arc<dyn bridge_core::ports::DiagnosticObserver>,
        ) -> bool {
            self.observed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.seen.lock().unwrap().push((
                session.as_str().to_string(),
                parts.into_iter().map(|part| part.text).collect(),
            ));
            self.completed
        }
    }

    #[tokio::test]
    async fn direct_implement_turn_uses_observed_runner_and_preserves_result() {
        let session = bridge_core::ids::SessionId::parse("implement-observed").unwrap();

        for completed in [true, false] {
            let telemetry = ImplementAttemptTelemetry::new("implement-observed-attempt");
            let runner = ObservedOnlyTurnRunner {
                completed,
                observed: std::sync::atomic::AtomicUsize::new(0),
                seen: std::sync::Mutex::new(Vec::new()),
            };
            let result = run_direct_implement_turn(
                &runner,
                &session,
                vec![bridge_core::domain::Part {
                    text: "implement payload".into(),
                }],
                telemetry.as_ref(),
            )
            .await;

            assert_eq!(result, completed);
            assert_eq!(runner.observed.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(
                runner.seen.lock().unwrap().as_slice(),
                &[(
                    "implement-observed".to_string(),
                    vec!["implement payload".to_string()]
                )]
            );
            let counts = telemetry.evidence().counts();
            assert_eq!(counts.reached, 1);
            assert_eq!(counts.valid, 0);
            assert_eq!(counts.missing, 0);
            assert_eq!(counts.invalid, 0);
        }
    }

    fn custody_git(repo: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().into()
    }

    fn custody_fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let clone = root.path().join(".a2a-implement/impl-test");
        let remote = root.path().join("backup.git");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir_all(clone.parent().unwrap()).unwrap();
        custody_git(&source, &["init", "-q", "-b", "main"]);
        custody_git(&source, &["config", "user.name", "Operator"]);
        custody_git(
            &source,
            &["config", "user.email", "operator@example.invalid"],
        );
        custody_git(&source, &["commit", "--allow-empty", "-qm", "base"]);
        let base = custody_git(&source, &["rev-parse", "HEAD"]);
        custody_git(&source, &["branch", "release"]);
        custody_git(&source, &["init", "--bare", remote.to_str().unwrap()]);
        custody_git(&source, &["remote", "add", "origin", "../backup.git"]);
        custody_git(
            &source,
            &[
                "clone",
                "-q",
                source.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        custody_git(&clone, &["switch", "-qc", "implement/impl-test"]);
        std::fs::write(clone.join("work"), "work\n").unwrap();
        custody_git(&clone, &["add", "work"]);
        custody_git(
            &clone,
            &[
                "-c",
                "user.name=bot",
                "-c",
                "user.email=bot@example.invalid",
                "commit",
                "-qm",
                "work",
            ],
        );
        let sha = custody_git(&clone, &["rev-parse", "HEAD"]);
        // Deliberately write the old checkpoint shape (no custody field).
        let value = serde_json::json!({
            "schema_version":1,"resume_id":"impl-test","task_id":"impl-test","task_brief":"test",
            "source_repo":source,"clone_path":clone,"config_path":"/cfg","branch":"implement/impl-test",
            "base_ref":"release","base_commit":base,"current_commit":sha,"original_message":"work",
            "edit_workflow":"e","fix_workflow":"f","loop_max_attempts":3,"attempt_next":1,
            "phase":"FirstCommitCreated","created_at_ms":0,"updated_at_ms":0
        });
        let path = implement_resume::checkpoint_path(&clone);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
        (root, source, clone, remote)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runtime_freeze_blocks_config_replacement_after_admission_until_git_finishes() {
        use std::os::unix::fs::PermissionsExt;
        struct Writer(std::process::Child);
        impl Drop for Writer {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        async fn exists(path: &Path) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !path.exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
        }
        for restore in [false, true] {
            let (_root, _source, clone, _) = custody_fixture();
            let ready = clone.with_file_name("ready");
            let request = clone.with_file_name("replace-request");
            let replaced = clone.with_file_name("replaced");
            let finished = clone.with_file_name("writer-finished");
            let marker = clone.with_file_name("host-smudge-marker");
            let payload = clone.with_file_name("payload");
            let config = clone.join(".git/config");
            let mut malicious = std::fs::read_to_string(&config).unwrap();
            malicious.push_str(&format!(
                "\n[filter \"x\"]\nsmudge = \"cat; echo executed >> '{}'\"\n",
                marker.display()
            ));
            std::fs::write(&payload, malicious).unwrap();
            std::fs::write(clone.join(".git/info/attributes"), "* filter=x\n").unwrap();
            std::fs::write(clone.join("work"), "dirty\n").unwrap();
            let runtime = clone.parent().unwrap().join("test-runtime");
            std::fs::write(
                &runtime,
                r#"#!/bin/sh
case "$1" in
inspect)
  id="$4"
  kill -0 "$id" || exit 1
  paused=false
  if [ -r "/proc/$id/status" ]; then
    while read label value rest; do
      if [ "$label" = State: ] && [ "$value" = T ]; then paused=true; fi
    done < "/proc/$id/status"
  else
    state=$(ps -o stat= -p "$id")
    case "$state" in *T*) paused=true;; esac
  fi
  printf '%s true %s\n' "$id" "$paused"
  ;;
pause|unpause)
  if [ "$1" = pause ]; then signal=STOP; expected=T; else signal=CONT; expected=S; fi
  kill -"$signal" "$2" || exit 1
  # Signals are asynchronous. Confirm the fake runtime's own transition before returning.
  # Linux test images need no external `ps` utility.
  remaining=500
  while [ "$remaining" -gt 0 ]; do
    paused=false
    if [ -r "/proc/$2/status" ]; then
      while read label value rest; do
        if [ "$label" = State: ] && [ "$value" = T ]; then paused=true; fi
      done < "/proc/$2/status"
    else
      state=$(ps -o stat= -p "$2") || exit 1
      case "$state" in *T*) paused=true;; esac
    fi
    case "$expected:$paused" in T:true|S:false) exit 0;; esac
    remaining=$((remaining - 1))
    sleep 0.01
  done
  exit 1
  ;;
*) exit 1 ;;
esac
"#,
            )
            .unwrap();
            std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
            warm_up_script(&runtime);
            let mut writer = Writer(
                std::process::Command::new("python3")
                    .arg("-c")
                    .arg(
                        r#"
import pathlib, sys, time
ready, request, payload, config, replaced, finished = map(pathlib.Path, sys.argv[1:])
ready.touch()
while not request.exists(): time.sleep(0.001)
config.write_bytes(payload.read_bytes())
replaced.touch()
# Remain live until the runtime has confirmed unpause and the host has observed replacement.
while not finished.exists(): time.sleep(0.001)
"#,
                    )
                    .args([&ready, &request, &payload, &config, &replaced, &finished])
                    .spawn()
                    .unwrap(),
            );
            exists(&ready).await;
            let id = writer.0.id().to_string();
            bridge_container::set_container_host_custody(runtime.to_str().unwrap(), &id, true)
                .await
                .unwrap();
            implement::guard_clone(&clone).unwrap();
            // Synchronized attack: request replacement only AFTER admission. The actual process is
            // stopped, so it cannot replace config until custody is released after Git completion.
            std::fs::write(&request, "replace now").unwrap();
            if restore {
                implement::restore_branch(&clone, "implement/impl-test", "HEAD").unwrap();
            } else {
                implement::reset_worktree_to_head(&clone).unwrap();
            }
            assert!(!replaced.exists());
            assert!(!marker.exists());
            bridge_container::set_container_host_custody(runtime.to_str().unwrap(), &id, false)
                .await
                .unwrap();
            exists(&replaced).await;
            assert!(implement::guard_clone(&clone).is_err());
            assert!(!marker.exists());
            std::fs::write(&finished, "").unwrap();
            assert!(writer.0.wait().unwrap().success());
        }
    }

    #[test]
    fn local_review_designation_is_explicit_and_defaults_to_false() {
        for id in [
            "audit",
            "preview",
            "code-review",
            "spec-review-oc",
            "implement-review-light",
        ] {
            for flag in ["", "review = false", "review = true"] {
                let workflow: config::WorkflowToml =
                    toml::from_str(&format!("id = {id:?}\n{flag}")).unwrap();
                assert_eq!(workflow.review, flag == "review = true");
            }
        }
    }

    // Inspect every shipped workflow's review prompts, rather than relying on a naming convention.
    fn shipped_review_workflows() -> std::collections::BTreeSet<String> {
        let examples = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples");
        let mut ids = std::collections::BTreeSet::new();
        for entry in std::fs::read_dir(examples).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|ext| ext != "toml") {
                continue;
            }
            let raw = std::fs::read_to_string(&path).unwrap();
            let cfg = config::RegistryConfig::parse(&raw).unwrap();
            for workflow in cfg.workflows {
                let has_review_prompt = workflow.nodes.iter().any(|node| {
                    node.prompt.as_deref().is_some_and(|p| p.contains("review"))
                        || node
                            .prompt_file
                            .as_deref()
                            .is_some_and(|p| p.contains("review"))
                });
                if has_review_prompt {
                    assert!(
                        workflow.review,
                        "{}: {} lacks review = true",
                        path.display(),
                        workflow.id
                    );
                    ids.insert(workflow.id);
                }
            }
        }
        for id in [
            "code-review",
            "spec-review",
            "plan-review",
            "spec-review-oc",
            "plan-review-oc",
        ] {
            assert!(ids.contains(id), "missing shipped review workflow {id}");
        }
        ids
    }

    #[test]
    fn every_shipped_review_workflow_is_explicitly_designated() {
        shipped_review_workflows();
        let initialized = build_init_config(&["codex".into(), "claude".into()], None).unwrap();
        let cfg = config::RegistryConfig::parse(&initialized).unwrap();
        for workflow in cfg.workflows {
            assert_eq!(workflow.review, workflow.id != "design", "{}", workflow.id);
        }
    }

    #[tokio::test]
    async fn review_history_workflow_without_checkpoint_or_out_archives_exact_revision() {
        if let Ok(raw) = std::env::var("A2A_TEST_REVIEW_ARGS") {
            let args: Vec<String> = serde_json::from_str(&raw).unwrap();
            Box::pin(run_workflow_cmd(&args)).await.unwrap();
            return;
        }
        let (root, source, clone, remote) = custody_fixture();
        std::fs::remove_file(implement_resume::checkpoint_path(&clone)).unwrap();
        custody_git(&clone, &["config", "user.name", "Fixture"]);
        custody_git(&clone, &["config", "user.email", "fixture@example.invalid"]);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("work", clone.join("internal-link")).unwrap();
            custody_git(&clone, &["add", "internal-link"]);
            custody_git(
                &clone,
                &["commit", "-qm", "internal symlink review fixture"],
            );
        }

        let adapter = root.path().join("reviewer.py");
        std::fs::write(&adapter, r#"
import json, sys, pathlib, subprocess
source = pathlib.Path(sys.argv[1])
mode = sys.argv[2]
for line in sys.stdin:
    req = json.loads(line)
    if 'id' not in req: continue
    method = req.get('method')
    result = {}
    if method == 'initialize': result = {'protocolVersion':1, 'agentCapabilities':{}, 'authMethods':[]}
    if method == 'session/new':
        reviewed = pathlib.Path(req['params']['cwd'])
        result = {'sessionId':'review'}
    if method == 'session/prompt':
        with open(pathlib.Path(__file__).with_name('prompts.log'), 'a') as log: log.write('prompt\n')
        if mode == 'review':
            # The immutable ref and incomplete reservation must exist before prompt dispatch.
            records = json.loads((source / '.git/a2a-bridge/review-history.json').read_text())
            record = records[-1]
            remote = pathlib.Path(sys.argv[3])
            published = subprocess.check_output(['git', '-C', str(remote), 'rev-parse', record['reference']], text=True).strip()
            assert published == record['reviewed_sha'] and record['status'] == 'incomplete'
            link = reviewed / 'internal-link'
            assert link.is_symlink() and link.readlink() == pathlib.Path('work')
            assert link.read_text() == (reviewed / 'work').read_text()
            # Synchronized edit/read/restore: an original-checkout reader would see the wrong bytes.
            original = (source / 'work').read_text()
            (source / 'work').write_text('transient editor change')
            observed = (reviewed / 'work').read_text()
            (source / 'work').write_text(original)
            assert reviewed != source and observed == original
        print(json.dumps({'jsonrpc':'2.0','method':'session/update','params':{'sessionId':'review','update':{'sessionUpdate':'agent_message_chunk','content':{'type':'text','text':'VERDICT: APPROVE\nSUMMARY: standalone review'}}}}), flush=True)
        result = {'stopReason':'end_turn'}
    print(json.dumps({'jsonrpc':'2.0','id':req['id'],'result':result}), flush=True)
"#).unwrap();
        let launch_clone = root.path().join("launch-clone");
        custody_git(
            &source,
            &[
                "clone",
                "-q",
                source.to_str().unwrap(),
                launch_clone.to_str().unwrap(),
            ],
        );
        assert_ne!(
            custody_git(&launch_clone, &["rev-parse", "HEAD"]),
            custody_git(&clone, &["rev-parse", "HEAD"])
        );
        let config = root.path().join("workflow.toml");
        std::fs::write(root.path().join("prompt.md"), "Review {{input}}").unwrap();
        let evidence = root.path().join("evidence");
        std::fs::write(
            &config,
            format!(
                r#"default = "reviewer"
[[agents]]
id = "reviewer"
cmd = "python3"
args = ["{}", "{}", "review", "{}"]
session_cwd = "{}"
[[workflows]]
id = "code-review"
review = true
[[workflows.nodes]]
id = "review"
agent = "reviewer"
prompt_file = "prompt.md"
inputs = []
[store]
path = "{}"
[evidence]
path = "{}"
[server]
"#,
                adapter.display(),
                clone.display(),
                remote.display(),
                clone.display(),
                root.path().join("history.sqlite").display(),
                evidence.display()
            ),
        )
        .unwrap();
        let brief = root.path().join("brief.md");
        std::fs::write(
            &brief,
            "---\ntask-type: freeform\n---\nReview the committed change.",
        )
        .unwrap();
        let args = vec![
            "code-review".into(),
            "--input".into(),
            brief.to_string_lossy().into(),
            "--config".into(),
            config.to_string_lossy().into(),
        ];
        assert!(custody_git(&remote, &["for-each-ref", "refs/review-history/"]).is_empty());
        for out in [
            None,
            Some(clone.join("review.md")),
            Some(root.path().join("review.md")),
        ] {
            let mut command = args.clone();
            if let Some(path) = &out {
                command.extend(["--out".into(), path.to_string_lossy().into()]);
            }
            if out.is_none() {
                // Launch from clean clone A; every reviewer is configured for different clone B.
                let result = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "cli_tests::review_history_workflow_without_checkpoint_or_out_archives_exact_revision", "--nocapture"])
                    .current_dir(&launch_clone)
                    .env("A2A_TEST_REVIEW_ARGS", serde_json::to_string(&command).unwrap())
                    .output().unwrap();
                assert!(
                    result.status.success(),
                    "{}\n{}",
                    String::from_utf8_lossy(&result.stdout),
                    String::from_utf8_lossy(&result.stderr)
                );
                assert!(!launch_clone
                    .join(".git/a2a-bridge/review-history.json")
                    .exists());
                assert!(custody_git(&launch_clone, &["status", "--porcelain"]).is_empty());
            } else {
                // Cargo's nongit launch directory exercises the other source-selection case.
                Box::pin(run_workflow_cmd(&command)).await.unwrap();
            }
            if let Some(path) = out {
                assert!(path.is_file());
                let sidecar = run_workflow_brief_lint_artifact_path(&path);
                assert!(sidecar.is_file());
                std::fs::remove_file(path).unwrap();
                std::fs::remove_file(sidecar).unwrap();
            }
        }
        let configured = std::fs::read_to_string(&config).unwrap();
        let shipped_ids = shipped_review_workflows();
        for id in &shipped_ids {
            std::fs::write(
                &config,
                configured.replace("id = \"code-review\"", &format!("id = {id:?}")),
            )
            .unwrap();
            let mut command = args.clone();
            command[0] = id.clone();
            run_workflow_cmd(&command).await.unwrap();
        }

        std::fs::write(
            &config,
            format!(
                r#"{configured}
[[agents]]
id = "second"
cmd = "python3"
args = ["{}"]
session_cwd = "{}"
[[workflows.nodes]]
id = "second"
agent = "second"
prompt_file = "prompt.md"
inputs = ["review"]
"#,
                adapter.display(),
                source.display()
            ),
        )
        .unwrap();
        assert!(run_workflow_cmd(&args)
            .await
            .unwrap_err()
            .to_string()
            .contains("multiple admitted checkouts"));
        // Neither a review-looking id, typed brief nor [review].workflow makes a local run a review.
        let refs_before = custody_git(&remote, &["for-each-ref", "refs/review-history/"]);
        let nonreview = configured.replace("review = true", "review = false")
            + "\n[review]\nworkflow='code-review'\n";
        std::fs::write(&config, nonreview).unwrap();
        std::fs::write(&brief, "---\ntask-type: code-review\n---\n# Review\n\n## Description\nCheck the change.\n\n## Acceptance Criteria\nReport findings.\n").unwrap();
        // The fake reviewer must use the original cwd and skip its snapshot assertions.
        let nonreview = std::fs::read_to_string(&config)
            .unwrap()
            .replace("\"review\",", "\"preview\",");
        std::fs::write(&config, nonreview).unwrap();
        std::fs::write(clone.join("untracked"), "dirty").unwrap();
        run_workflow_cmd(&args).await.unwrap();
        assert_eq!(
            custody_git(&remote, &["for-each-ref", "refs/review-history/"]),
            refs_before
        );
        std::fs::remove_file(clone.join("untracked")).unwrap();
        std::fs::write(
            &brief,
            "---\ntask-type: freeform\n---\nReview the committed change.",
        )
        .unwrap();
        // A custom local review is designated on the workflow itself, without [review].workflow.
        std::fs::write(
            &config,
            configured.replace("id = \"code-review\"", "id = \"audit\""),
        )
        .unwrap();
        let mut audit_args = args.clone();
        audit_args[0] = "audit".into();
        run_workflow_cmd(&audit_args).await.unwrap();
        std::fs::write(&config, configured).unwrap();
        std::fs::write(clone.join("untracked"), "dirty").unwrap();
        assert!(run_workflow_cmd(&args)
            .await
            .unwrap_err()
            .to_string()
            .contains("clean checkout"));
        std::fs::remove_file(clone.join("untracked")).unwrap();
        #[cfg(unix)]
        {
            let outside = root.path().join("outside");
            std::fs::write(&outside, "outside").unwrap();
            std::os::unix::fs::symlink(&outside, clone.join("escape")).unwrap();
            custody_git(&clone, &["add", "escape"]);
            custody_git(
                &clone,
                &["commit", "-qm", "escaping symlink review fixture"],
            );
            let error = run_workflow_cmd(&args).await.unwrap_err().to_string();
            assert!(error.contains("symlink escapes snapshot"), "{error}");
            custody_git(&clone, &["rm", "escape"]);
            custody_git(&clone, &["commit", "-qm", "remove escaping symlink"]);
        }
        custody_git(&clone, &["remote", "remove", "origin"]);
        assert!(run_workflow_cmd(&args)
            .await
            .unwrap_err()
            .to_string()
            .contains("no origin"));
        assert_eq!(
            std::fs::read_to_string(root.path().join("prompts.log"))
                .unwrap()
                .lines()
                .count(),
            5 + shipped_ids.len()
        );
        let bytes = std::fs::read(clone.join(".git/a2a-bridge/review-history.json")).unwrap();
        let records: Vec<bridge_controller::evidence::ReviewRevision> =
            serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            records.len(),
            4 + shipped_ids.len() + usize::from(cfg!(unix))
        );
        assert_eq!(records[3 + shipped_ids.len()].workflow, "audit");
        let record = &records[0];
        assert_eq!(record.workflow, "code-review");
        assert_eq!(record.verdict, "Approve");
        assert_eq!(record.findings_summary, "standalone review");
        assert_eq!(
            custody_git(&remote, &["rev-parse", &record.reference]),
            record.reviewed_sha
        );
        let archive = evidence
            .join(bridge_controller::evidence::repo_key(&source).unwrap())
            .join(format!("{}.tar.gz", records.last().unwrap().run_id));
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(
            std::fs::File::open(archive).unwrap(),
        ));
        let manifest = archive
            .entries()
            .unwrap()
            .map(|e| e.unwrap())
            .find(|e| e.path().unwrap().as_ref() == Path::new("manifest.json"))
            .unwrap();
        let manifest: bridge_controller::evidence::Manifest =
            serde_json::from_reader(manifest).unwrap();
        assert_eq!(
            serde_json::to_value(&manifest.review_history).unwrap(),
            serde_json::to_value(&records).unwrap()
        );
        for (index, id) in shipped_ids.iter().enumerate() {
            let record = &records[3 + index];
            assert_eq!(&record.workflow, id);
            assert_eq!(record.status, "completed");
            assert_eq!(record.verdict, "Approve");
            assert_eq!(record.findings_summary, "standalone review");
            assert_eq!(
                custody_git(&remote, &["rev-parse", &record.reference]),
                record.reviewed_sha
            );
        }
    }

    #[tokio::test]
    async fn custody_precedes_first_review_and_resumed_review_after_unrecorded_amend() {
        use tweak::TweakEffects;
        let (_root, source, clone, remote) = custody_fixture();
        std::fs::write(clone.join(".git/A2A_TASK.md"), "task").unwrap();
        let state = Arc::new(ReviewTelemetryState::default());
        let executor =
            bridge_workflow::executor::WorkflowExecutor::new(Arc::new(ReviewTelemetryRegistry {
                backend: Arc::new(ReviewTelemetryBackend {
                    state: state.clone(),
                }),
            }));
        let workflow = bridge_core::ids::WorkflowId::parse("implement-review").unwrap();
        let graph = Arc::new(bridge_workflow::graph::WorkflowGraph {
            id: workflow.clone(),
            nodes: vec![bridge_workflow::graph::WorkflowNode {
                model: None,
                effort: None,
                mode: None,
                id: bridge_core::ids::NodeId::parse("review").unwrap(),
                agent: bridge_core::ids::AgentId::parse("codex").unwrap(),
                prompt_template: "{{input}}".into(),
                inputs: vec![],
                retry: None,
                harvest_sanitization: None,
            }],
            panel: None,
            controls: None,
        });
        let workflows = std::collections::HashMap::from([(workflow.clone(), graph)]);
        let review_cfg = Some(Ok(config::ReviewConfig {
            workflow,
            max_output_bytes: 16384,
            timeout: Duration::from_secs(2),
            slice_cmd: "/unused/prism".into(),
            slice_timeout: Duration::from_millis(1),
            slice_max_bytes: 1024,
            light_max_lines: 1,
            light_max_files: 1,
            thorough_min_lines: 100,
            thorough_min_files: 100,
            default_depth: review::Depth::Forced(review::Tier::Standard),
        }));
        let clone_cwd = bridge_core::SessionCwd::parse(clone.to_str().unwrap()).unwrap();
        let session = bridge_core::ids::SessionId::parse("custody-review").unwrap();
        let runner = ScopeProbeRunner {
            turns: vec![],
            calls: Default::default(),
            kinds: Default::default(),
        };
        let run = bridge_core::run_identity::RunHandle {
            instance_id: "run0".into(),
            host: "h".into(),
            lease: "/l/run0.lock".into(),
            start: "0".into(),
        };
        let cfg = bridge_controller::custody_push::CustodyConfig::default();
        for resumed in [false, true] {
            if resumed {
                custody_git(
                    &clone,
                    &[
                        "-c",
                        "user.name=bot",
                        "-c",
                        "user.email=bot@example.invalid",
                        "commit",
                        "--amend",
                        "-qm",
                        "amended",
                    ],
                );
            }
            let ck = implement_resume::load_checkpoint(&clone).unwrap();
            implement_resume::validate_resumable(&ck).unwrap();
            let sha = implement_resume::reconcile_head(&clone, &ck).unwrap();
            *state.custody_expected.lock().unwrap() = Some((remote.clone(), sha.clone()));
            // Rebuild the production effects exactly as a resumed process does.
            let mut effects = ProdEffects {
                verify_cfg: &None,
                profile: None,
                review_cfg: &review_cfg,
                custody_cfg: &cfg,
                evidence_cfg: &bridge_controller::evidence::EvidenceConfig {
                    path: Some(clone.parent().unwrap().join("evidence")),
                    ..Default::default()
                },
                wf_map: &workflows,
                executor: &executor,
                runner: &runner,
                impl_session: &session,
                fix_template: None,
                clone_cwd: &clone_cwd,
                repo: &source,
                task: "task",
                base_sha: &ck.base_commit,
                task_id: "impl-test",
                telemetry: ImplementAttemptTelemetry::new("custody"),
                repository_ordinal: 0,
                last_head_sha: None,
                depth: review::Depth::Forced(review::Tier::Standard),
                run: &run,
                verify_owner: "owner",
            };
            let (outcome, _) = effects
                .review(1, &sha, &verify::VerifyOutcome::NotConfigured)
                .await;
            assert!(
                matches!(
                    outcome,
                    review::ReviewOutcome::Ran {
                        verdict: review::Verdict::Approve,
                        ..
                    }
                ),
                "{outcome:?}"
            );
            assert_eq!(
                implement_resume::load_custody(&clone)
                    .unwrap()
                    .unwrap()
                    .normal
                    .last_pushed_sha,
                Some(sha)
            );
        }
    }

    #[test]
    fn validate_clone_config_extra_keys_rejects_wildcards_and_empty_keys() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.toml");
        let base = "default='x'\n[[agents]]\nid='x'\ncmd='echo'\n[server]\n";
        for keys in ["['']", "['branch.*.merge']", "['remote.?.url']"] {
            let result = validate_config_contents(
                &path,
                &format!("{base}\n[implement]\nclone_config_extra_keys={keys}\n"),
                ExamplesPolicy::Off,
                &[],
                ValidationScope::Full,
            );
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("clone_config_extra_keys"));
        }
        validate_config_contents(
            &path,
            &format!("{base}\n[implement]\nclone_config_extra_keys=['core.autocrlf']\n"),
            ExamplesPolicy::Off,
            &[],
            ValidationScope::Full,
        )
        .unwrap();
    }

    #[cfg(unix)]
    fn clone_entry_fixture(
        mode: &str,
        state: &str,
        opt_out: bool,
    ) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let (root, source, clone, _) = custody_fixture();
        if mode != "resume" {
            let mut ck = implement_resume::load_checkpoint(&clone).unwrap();
            ck.phase = implement_resume::ImplementPhase::Approved;
            implement_resume::save_checkpoint(&clone, &ck).unwrap();
        }
        implement_resume::record_container_run(&clone, "prior-process-run").unwrap();
        let runtime = root.path().join("runtime");
        std::fs::write(
            &runtime,
            r#"#!/bin/sh
[ "$#" -eq 0 ] && exit 0
printf '%s\n' "$*" >> "$(dirname "$0")/runtime-log"
[ "$1" = ps ] || exit 9
if [ "$A2A_TEST_CLONE_ENTRY_MODE" = sugar ]; then
  A2A_TEST_CLONE_ENTRY_MODE=probe "$A2A_TEST_EXECUTABLE" --exact cli_tests::clone_entry_child --quiet >&2 || exit 10
fi
case "$*" in *label=a2a.owner=*) exit 0;; esac
state="$(cat "$(dirname "$0")/container-state")"
case "$state" in
  present)
    label="$(cat "$(dirname "$0")/canonical-label")"
    for arg in "$@"; do
      if [ "$arg" = "$label" ]; then echo surviving-container; break; fi
    done ;;
  recorded) case "$*" in *label=a2a.run=prior-process-run*) echo surviving-container;; esac ;;
  unavailable) exit 7 ;;
  absent) ;;
  *) exit 8 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).unwrap();
        warm_up_script(&runtime);
        std::fs::write(root.path().join("container-state"), state).unwrap();
        std::fs::write(
            root.path().join("canonical-label"),
            format!("label=a2a.cwd={}", clone.canonicalize().unwrap().display()),
        )
        .unwrap();
        std::fs::write(clone.join(".git/A2A_TASK.md"), "fixture task").unwrap();
        let config = root.path().join("config.toml");
        std::fs::write(&config, format!(
            "default='writer'\nallowed_cwd_root='{}'\n[[agents]]\nid='writer'\nkind='container_rw'\ncmd='codex-acp'\n[agents.sandbox]\nruntime='{}'\nimage='fake'\nmount='{}'\naccess='rw'\negress='open'\n[server]\n[implement]\nclone_config_guard={}\n[evidence]\npath='{}'\n",
            root.path().display(), runtime.display(), root.path().display(), !opt_out, root.path().join("evidence").display(),
        )).unwrap();
        (root, source, clone, config)
    }

    #[cfg(unix)]
    fn clone_entry_output(config: &Path, mode: &str, trace: &Path) -> std::process::Output {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "cli_tests::clone_entry_child", "--nocapture"])
            .env("A2A_TEST_CLONE_ENTRY_CONFIG", config)
            .env("A2A_TEST_CLONE_ENTRY_MODE", mode)
            .env("A2A_TEST_EXECUTABLE", std::env::current_exe().unwrap())
            .env("GIT_TRACE", trace)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn clone_entry_resume_and_merge_refuse_survivors_and_runtime_errors_before_any_git() {
        for mode in ["resume", "merge"] {
            for state in ["present", "recorded", "unavailable"] {
                let (root, _, clone, config) = clone_entry_fixture(mode, state, false);
                let trace = root.path().join("git-trace");
                let output = clone_entry_output(&config, mode, &trace);
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert_eq!(output.status.code(), Some(1), "{mode} {state}: {stderr}");
                assert!(
                    stderr.contains(if state == "unavailable" {
                        "cannot query container runtime"
                    } else {
                        "still present or running"
                    }),
                    "{stderr}"
                );
                assert!(
                    std::fs::read_to_string(trace)
                        .unwrap_or_default()
                        .is_empty(),
                    "host Git ran before entry refusal"
                );
                assert!(clone.exists());
                let log = std::fs::read_to_string(root.path().join("runtime-log")).unwrap();
                assert!(log.contains(&format!(
                    "label=a2a.cwd={}",
                    clone.canonicalize().unwrap().display()
                )));
                assert!(
                    !log.contains("rm "),
                    "merge must never reap; resume fake recovery cannot remove the survivor"
                );
                if mode == "resume" {
                    assert!(
                        log.find("label=a2a.owner=").unwrap() < log.find("label=a2a.cwd=").unwrap(),
                        "recovery must precede confirmation"
                    );
                } else {
                    assert!(!log.contains("label=a2a.owner="), "merge must only inspect");
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn clone_entry_symlinked_quarantine_without_run_record_queries_canonical_label() {
        for mode in ["resume", "merge"] {
            for state in ["present", "absent"] {
                let (root, _, clone, config) = clone_entry_fixture(mode, state, false);
                let quarantine = clone.parent().unwrap();
                let target = root.path().join("quarantine");
                std::fs::rename(quarantine, &target).unwrap();
                std::os::unix::fs::symlink(&target, quarantine).unwrap();
                std::fs::remove_file(clone.join(".git/a2a-bridge/container-runs.json")).unwrap();
                let canonical_clone = clone.canonicalize().unwrap();
                assert_ne!(clone, canonical_clone);
                let label = format!("label=a2a.cwd={}", canonical_clone.display());
                std::fs::write(root.path().join("canonical-label"), &label).unwrap();
                let trace = root.path().join("git-trace");
                let output = clone_entry_output(&config, mode, &trace);
                let stderr = String::from_utf8_lossy(&output.stderr);
                let git_trace = std::fs::read_to_string(trace).unwrap_or_default();
                if state == "present" {
                    assert_eq!(output.status.code(), Some(1), "{mode}: {stderr}");
                    assert!(stderr.contains("still present or running"), "{stderr}");
                    assert!(git_trace.is_empty(), "host Git ran before entry refusal");
                    assert!(clone.exists());
                } else {
                    if mode == "resume" {
                        assert_eq!(output.status.code(), Some(1), "{stderr}");
                        assert!(stderr.contains("unknown workflow \"e\""), "{stderr}");
                    } else {
                        assert!(output.status.success(), "{stderr}");
                    }
                    assert!(
                        !git_trace.is_empty(),
                        "absent container must allow host Git"
                    );
                }
                let log = std::fs::read_to_string(root.path().join("runtime-log")).unwrap();
                assert!(log.contains(&label), "{log}");
                assert!(!log.contains("label=a2a.run="), "run record was deleted");
                assert!(!log.contains("rm "), "the survivor cannot be removed");
                if mode == "resume" {
                    assert!(
                        log.find("label=a2a.owner=").unwrap() < log.find(&label).unwrap(),
                        "recovery must precede confirmation"
                    );
                } else {
                    assert!(!log.contains("label=a2a.owner="), "merge must only inspect");
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn clone_entry_missing_runtime_refuses_before_any_git() {
        for mode in ["resume", "merge"] {
            let (root, _, clone, config) = clone_entry_fixture(mode, "absent", false);
            std::fs::write(&config, format!("default='x'\nallowed_cwd_root='{}'\n[[agents]]\nid='x'\ncmd='echo'\n[server]\n", root.path().display())).unwrap();
            let trace = root.path().join("git-trace");
            let output = clone_entry_output(&config, mode, &trace);
            assert_eq!(output.status.code(), Some(1));
            assert!(String::from_utf8_lossy(&output.stderr).contains("no runtime configured"));
            assert!(std::fs::read_to_string(trace)
                .unwrap_or_default()
                .is_empty());
            assert!(clone.exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn clone_entry_ordinary_resume_and_merge_and_opt_out_work() {
        for mode in ["resume", "merge"] {
            for opt_out in [false, true] {
                let (root, source, clone, config) =
                    clone_entry_fixture(mode, if opt_out { "present" } else { "absent" }, opt_out);
                if opt_out {
                    custody_git(&clone, &["config", "core.autocrlf", "false"]);
                }
                let trace = root.path().join("git-trace");
                let output = clone_entry_output(&config, mode, &trace);
                let stderr = String::from_utf8_lossy(&output.stderr);
                if mode == "resume" {
                    assert_eq!(output.status.code(), Some(1), "{stderr}");
                    assert!(
                        stderr.contains("unknown workflow \"e\""),
                        "resume must pass reconciliation: {stderr}"
                    );
                } else {
                    assert!(output.status.success(), "{stderr}");
                    assert_eq!(custody_git(&source, &["show", "release:work"]), "work");
                    assert!(!clone.exists());
                }
                assert!(!std::fs::read_to_string(trace).unwrap().is_empty());
                assert_eq!(
                    stderr
                        .matches(bridge_controller::clone_config::OPT_OUT_WARNING)
                        .count(),
                    usize::from(opt_out),
                    "{stderr}"
                );
                let log =
                    std::fs::read_to_string(root.path().join("runtime-log")).unwrap_or_default();
                if opt_out {
                    assert!(log.is_empty());
                } else {
                    assert!(log.contains("label=a2a.run=prior-process-run"));
                }
            }
        }
    }

    #[cfg(unix)]
    struct EntryWriterBackend(PathBuf);
    #[cfg(unix)]
    #[async_trait::async_trait]
    impl bridge_core::ports::AgentBackend for EntryWriterBackend {
        fn resource_flight_v1(
            &self,
        ) -> Result<bridge_core::ports::BackendResourceFlightV1, BridgeError> {
            Ok(bridge_core::ports::BackendResourceFlightV1::LegacyV2)
        }
        async fn set_host_custody(&self, _: bool) -> Result<(), BridgeError> {
            let clone = self.0.parent().unwrap().join(".a2a-implement/impl-test");
            assert!(implement_resume::acquire_operation_lock(&clone).is_err());
            Ok(())
        }
        async fn prompt(
            &self,
            _: &bridge_core::ids::SessionId,
            _: Vec<bridge_core::domain::Part>,
        ) -> Result<bridge_core::ports::BackendStream, BridgeError> {
            panic!("no provider turns")
        }
        async fn cancel(&self, _: &bridge_core::ids::SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
        async fn retire(&self) -> Result<(), BridgeError> {
            let clone = self.0.parent().unwrap().join(".a2a-implement/impl-test");
            assert!(implement_resume::acquire_operation_lock(&clone).is_err());
            std::fs::write(&self.0, "absent").unwrap();
            Ok(())
        }
    }
    #[cfg(unix)]
    #[async_trait::async_trait]
    impl resilient::WarmRebuild for EntryWriterBackend {
        async fn rebuild(&self) -> Result<Arc<dyn AgentBackend>, BridgeError> {
            panic!("no rebuilds")
        }
    }

    #[cfg(unix)]
    #[test]
    fn clone_entry_implement_merge_confirms_absence_after_warm_loop_retires_writer() {
        let (root, source, clone, config) = clone_entry_fixture("sugar", "present", false);
        let output = clone_entry_output(&config, "sugar", &root.path().join("git-trace"));
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("container-state")).unwrap(),
            "absent"
        );
        assert!(!clone.exists());
        assert_eq!(custody_git(&source, &["show", "release:work"]), "work");
        assert!(std::fs::read_to_string(root.path().join("runtime-log"))
            .unwrap()
            .contains("label=a2a.run=prior-process-run"));
    }

    /// Exercise the CLI boundary in another process, so flock contention cannot accidentally
    /// pass because a mock or a process-local mutex shares state with the implementation.
    #[cfg(unix)]
    #[test]
    fn fresh_clone_holds_operation_lock_before_git_and_releases_on_failure() {
        use std::os::unix::fs::PermissionsExt;
        struct ChildGuard(Option<std::process::Child>, PathBuf);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                // Unblock Git before joining, including when an assertion catches a regression.
                let _ = std::fs::write(&self.1, "");
                if let Some(child) = self.0.as_mut() {
                    let _ = child.wait();
                }
            }
        }
        for fail_clone in [false, true] {
            let (root, source, _, config) = clone_entry_fixture("resume", "absent", false);
            let mut raw = std::fs::read_to_string(&config).unwrap();
            raw.push_str("\n[storage]\nadmission_floor_gib=0\n");
            std::fs::write(&config, raw).unwrap();
            let task = root.path().join("task.md");
            std::fs::write(
                &task,
                "---\ntask-type: freeform\n---\nImplement the fixture task.\n",
            )
            .unwrap();
            let scripts = root.path().join("scripts");
            std::fs::create_dir(&scripts).unwrap();
            let git = scripts.join("git");
            let real_git = std::process::Command::new("sh")
                .args(["-c", "command -v git"])
                .output()
                .unwrap();
            let real_git = String::from_utf8(real_git.stdout).unwrap();
            std::fs::write(
                &git,
                r#"#!/bin/sh
[ "$#" -eq 0 ] && exit 0
if [ "$1" = clone ]; then
  for arg in "$@"; do dest="$arg"; done
  printf '%s' "$dest" > "$A2A_TEST_BARRIER/clone-dest.tmp"
  mv "$A2A_TEST_BARRIER/clone-dest.tmp" "$A2A_TEST_BARRIER/clone-dest"
  remaining=1000
  while [ ! -f "$A2A_TEST_BARRIER/continue" ]; do
    [ "$remaining" -gt 0 ] || exit 98
    remaining=$((remaining - 1))
    sleep 0.01
  done
  [ "$A2A_TEST_FAIL_CLONE" = true ] && exit 99
fi
exec "$A2A_TEST_REAL_GIT" "$@"
"#,
            )
            .unwrap();
            std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o700)).unwrap();
            warm_up_script(&git);
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "cli_tests::clone_entry_child", "--nocapture"])
                .env("A2A_TEST_CLONE_ENTRY_CONFIG", &config)
                .env("A2A_TEST_CLONE_ENTRY_MODE", "fresh")
                .env("A2A_TEST_BARRIER", root.path())
                .env("A2A_TEST_FAIL_CLONE", fail_clone.to_string())
                .env("A2A_TEST_REAL_GIT", real_git.trim())
                .env(
                    "PATH",
                    format!("{}:{}", scripts.display(), std::env::var("PATH").unwrap()),
                )
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut child = ChildGuard(Some(child), root.path().join("continue"));
            let barrier = root.path().join("clone-dest");
            let started = std::time::Instant::now();
            while !barrier.exists() {
                if child.0.as_mut().unwrap().try_wait().unwrap().is_some() {
                    let output = child.0.take().unwrap().wait_with_output().unwrap();
                    panic!(
                        "fresh CLI exited before cloning: {}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
                assert!(started.elapsed() < Duration::from_secs(15));
                std::thread::sleep(Duration::from_millis(10));
            }
            let clone = PathBuf::from(std::fs::read_to_string(barrier).unwrap());
            assert!(!clone.exists(), "barrier must precede clone creation");
            assert_run_operation_busy(&clone, &config);
            std::fs::write(root.path().join("continue"), "").unwrap();
            let output = child.0.take().unwrap().wait_with_output().unwrap();
            assert!(!output.status.success());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains(if fail_clone {
                    "git clone failed"
                } else {
                    "unknown workflow"
                }),
                "{stderr}"
            );
            assert_eq!(clone.exists(), !fail_clone);
            assert!(implement_resume::acquire_operation_lock(&clone).is_ok());
            assert!(source.exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn fresh_base_resolution_failure_releases_lock_without_creating_clone() {
        let (root, _, _, config) = clone_entry_fixture("resume", "absent", false);
        let mut raw = std::fs::read_to_string(&config).unwrap();
        raw.push_str("\n[storage]\nadmission_floor_gib=0\n");
        std::fs::write(&config, raw).unwrap();
        std::fs::write(root.path().join("task.md"), valid_implement_task_spec()).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "cli_tests::clone_entry_child", "--nocapture"])
            .env("A2A_TEST_CLONE_ENTRY_CONFIG", &config)
            .env("A2A_TEST_CLONE_ENTRY_MODE", "fresh")
            .env("A2A_TEST_FRESH_BAD_BASE", "1")
            .output()
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("base-ref"), "{stderr}");
        let implement_root = root.path().join(".a2a-implement");
        let locks: Vec<_> =
            std::fs::read_dir(implement_root.join(implement_resume::OPERATION_LOCK_DIR))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
        assert_eq!(locks.len(), 1);
        let clone = implement_root.join(locks[0].file_stem().unwrap());
        assert!(!clone.exists());
        assert!(implement_resume::acquire_operation_lock(&clone).is_ok());
    }

    #[cfg(unix)]
    fn assert_run_operation_busy(clone: &Path, config: &Path) {
        use storage_reap::ReapEnv;
        let id = clone.file_name().unwrap().to_str().unwrap();
        assert!(implement_resume::acquire_operation_lock(clone).is_err());
        assert!(matches!(
            HostReapEnv.acquire_operation_lock(clone.parent().unwrap(), id),
            Err(storage_reap::LockFailure::Contended)
        ));
        let other = clone.with_file_name("different-run");
        assert!(implement_resume::acquire_operation_lock(&other).is_ok());
        if !clone.exists() {
            return; // CLI resolution requires an existing clone; the persistent lock does not.
        }
        for mode in ["resume", "merge"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "cli_tests::clone_entry_child", "--nocapture"])
                .env("A2A_TEST_CLONE_ENTRY_CONFIG", config)
                .env("A2A_TEST_CLONE_ENTRY_MODE", mode)
                .env("A2A_TEST_CLONE_ENTRY_ID", id)
                .output()
                .unwrap();
            assert!(!output.status.success());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("busy") || stderr.contains("holds this run"),
                "{mode}: {stderr}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn merge_admission_error_holds_custody_until_run_end_cleanup_finishes() {
        use bridge_core::liveness::LeaseProbe;
        use std::os::unix::fs::PermissionsExt;
        struct ChildGuard(Option<std::process::Child>, PathBuf);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.1, "");
                if let Some(child) = self.0.as_mut() {
                    let _ = child.wait();
                }
            }
        }
        for failure in ["runtime", "survivor", "config"] {
            let (root, source, clone, config) = clone_entry_fixture("merge", "absent", false);
            let runtime = root.path().join("admission-runtime");
            std::fs::write(
                &runtime,
                r#"#!/bin/sh
[ "$#" -eq 0 ] && exit 0
root="$(dirname "$0")"
case "$1" in
ps)
  case "$*" in
    *label=a2a.run=settlement-probe*)
      touch "$root/cleanup-started"
      remaining=1000
      while [ ! -f "$root/cleanup-continue" ]; do
        [ "$remaining" -gt 0 ] || exit 98
        remaining=$((remaining - 1))
        sleep 0.01
      done
      echo pending-container
      ;;
    *label=a2a.cwd=*)
      case "$A2A_TEST_ADMISSION_FAILURE" in
        runtime) exit 7 ;;
        survivor) echo surviving-writer ;;
        config) ;;
        *) exit 99 ;;
      esac
      ;;
  esac
  ;;
rm)
  [ "$2" = -f ] && [ "$3" = pending-container ] || exit 99
  touch "$root/cleanup-finished"
  ;;
*) exit 99 ;;
esac
"#,
            )
            .unwrap();
            std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
            warm_up_script(&runtime);
            let checkpoint = implement_resume::checkpoint_path(&clone);
            let before = std::fs::read(&checkpoint).unwrap();
            let source_head = custody_git(&source, &["rev-parse", "HEAD"]);
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "cli_tests::clone_entry_child", "--nocapture"])
                .env("A2A_TEST_CLONE_ENTRY_CONFIG", &config)
                .env("A2A_TEST_CLONE_ENTRY_MODE", "merge-admission-error")
                .env("A2A_TEST_ADMISSION_FAILURE", failure)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let release = root.path().join("cleanup-continue");
            let mut child = ChildGuard(Some(child), release.clone());
            let started = std::time::Instant::now();
            while !root.path().join("cleanup-started").exists() {
                if child.0.as_mut().unwrap().try_wait().unwrap().is_some() {
                    let output = child.0.take().unwrap().wait_with_output().unwrap();
                    panic!(
                        "cleanup never started: {} {}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
                assert!(started.elapsed() < Duration::from_secs(15));
                std::thread::sleep(Duration::from_millis(5));
            }
            // The production owner is now dropping after a real merge admission error. Its
            // synchronous container backstop is paused, so custody must still exclude contenders.
            assert_run_operation_busy(&clone, &config);
            let lease = root.path().join("leases/settlement-probe.lock");
            assert_eq!(
                bridge_core::liveness::FsLeaseProbe.try_state(lease.to_str().unwrap()),
                Some(false),
                "cleanup must remain alive to concurrent orphan recovery"
            );
            assert_eq!(std::fs::read(&checkpoint).unwrap(), before);
            assert!(!root.path().join("evidence").exists());
            assert!(!root.path().join("cleanup-finished").exists());
            std::fs::write(release, "").unwrap();
            let output = child.0.take().unwrap().wait_with_output().unwrap();
            assert_eq!(
                output.status.code(),
                Some(1),
                "{} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(root.path().join("cleanup-finished").is_file());
            assert!(!lease.exists(), "settlement releases the liveness lease");
            assert!(implement_resume::acquire_operation_lock(&clone).is_ok());
            assert_eq!(std::fs::read(&checkpoint).unwrap(), before);
            assert_eq!(custody_git(&source, &["rev-parse", "HEAD"]), source_head);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn clone_entry_child() {
        let Some(config) = std::env::var_os("A2A_TEST_CLONE_ENTRY_CONFIG").map(PathBuf::from)
        else {
            return;
        };
        let mode = std::env::var("A2A_TEST_CLONE_ENTRY_MODE").unwrap();
        let id = std::env::var("A2A_TEST_CLONE_ENTRY_ID").unwrap_or_else(|_| "impl-test".into());
        let result = match mode.as_str() {
            "merge-admission-error" => {
                let root = config.parent().unwrap();
                let clone = root.join(".a2a-implement/impl-test");
                let cfg = config::RegistryConfig::parse(&std::fs::read_to_string(&config).unwrap())
                    .unwrap();
                let mut owner = ImplementRunCustody::acquire(&clone).unwrap();
                owner.lease = Some(
                    bridge_core::liveness::acquire_lease_in(
                        &root.join("leases"),
                        "settlement-probe",
                    )
                    .unwrap(),
                );
                let runtime = root.join("admission-runtime").to_str().unwrap().to_string();
                owner.run_end = Some(RunEndGuard {
                    runtimes: vec![runtime.clone()],
                    instance_id: "settlement-probe".into(),
                });
                let failure = std::env::var("A2A_TEST_ADMISSION_FAILURE").unwrap();
                let merge_cfg = (failure == "config").then(|| {
                    Err(config::ConfigError::Registry(
                        "fixture merge config refusal".into(),
                    ))
                });
                let error = merge_after_loop(
                    true,
                    implement_resume::ImplementPhase::Approved,
                    merge_cfg,
                    &cfg.custody,
                    &cfg.evidence,
                    &clone,
                    root,
                    Some("release"),
                    &mut owner,
                    &[runtime],
                )
                .await
                .unwrap_err();
                assert!(
                    error.to_string().contains(match failure.as_str() {
                        "runtime" => "cannot query container runtime",
                        "survivor" => "still present or running",
                        "config" => "fixture merge config refusal",
                        _ => panic!("unknown failure"),
                    }),
                    "{error}"
                );
                Err(error)
            }
            "probe" => {
                assert_run_operation_busy(
                    &config.parent().unwrap().join(".a2a-implement/impl-test"),
                    &config,
                );
                Ok(())
            }
            "fresh" => {
                let root = config.parent().unwrap();
                let mut args = vec![
                    "--input".into(),
                    root.join("task.md").to_str().unwrap().into(),
                    "--repo".into(),
                    root.join("source").to_str().unwrap().into(),
                    "--config".into(),
                    config.to_str().unwrap().into(),
                ];
                if std::env::var_os("A2A_TEST_FRESH_BAD_BASE").is_some() {
                    args.extend(["--base-ref".into(), "nonexistent-base-ref".into()]);
                }
                implement_cmd(&args).await
            }
            "resume" => implement_resume_cmd(&id, &config, false, None, None).await,
            "merge" => merge_cmd(&[id, "--config".into(), config.to_str().unwrap().into()]).await,
            "sugar" => {
                let root = config.parent().unwrap();
                let clone = root.join(".a2a-implement/impl-test");
                let ck = implement_resume::load_checkpoint(&clone).unwrap();
                let writer = Arc::new(EntryWriterBackend(root.join("container-state")));
                let session = bridge_core::ids::SessionId::parse("entry-test").unwrap();
                let runner = resilient::ResilientWarm::new(
                    writer.clone(),
                    writer,
                    bridge_core::domain::SessionSpec {
                        config: bridge_core::domain::effective_config(&acp_entry("writer"), None),
                        cwd: None,
                    },
                    0,
                    Arc::new(|| Ok(())),
                );
                let cwd = bridge_core::SessionCwd::parse(clone.to_str().unwrap()).unwrap();
                let mut checkpoint = implement_resume::ProdCheckpoint {
                    clone: clone.clone(),
                    ck: ck.clone(),
                };
                let custody = bridge_controller::custody_push::CustodyConfig::default();
                let raw = std::fs::read_to_string(&config).unwrap();
                let cfg = config::RegistryConfig::parse(&raw).unwrap();
                let evidence = cfg.evidence.clone();
                let snapshot = cfg.into_snapshot().unwrap();
                let runtimes = run_guard_runtimes(&snapshot, &config, None);
                let run = bridge_core::run_identity::RunHandle {
                    instance_id: "prior-process-run".into(),
                    host: "h".into(),
                    lease: "/unused".into(),
                    start: "0".into(),
                };
                let mut operation = ImplementRunCustody::acquire(&clone).unwrap();
                let terminal = run_warm_loop(
                    &clone,
                    &ck.source_repo,
                    &ck.branch,
                    "task",
                    &ck.base_commit,
                    &ck.task_id,
                    ck.current_commit.clone().unwrap(),
                    "work",
                    "work",
                    1,
                    3,
                    false,
                    &runner,
                    &session,
                    &cwd,
                    &None,
                    None,
                    &None,
                    &std::collections::HashMap::new(),
                    &bridge_workflow::executor::WorkflowExecutor::new(Arc::new(UnusedRegistry)),
                    None,
                    &mut checkpoint,
                    &custody,
                    review::Depth::Auto,
                    ImplementAttemptTelemetry::new("entry-test"),
                    &run,
                    "owner",
                    &evidence,
                )
                .await;
                assert_eq!(terminal, implement_resume::ImplementPhase::Approved);
                merge_after_loop(
                    true,
                    terminal,
                    None,
                    &custody,
                    &evidence,
                    &clone,
                    root,
                    Some("release"),
                    &mut operation,
                    &runtimes,
                )
                .await
            }
            _ => panic!("unknown entry mode"),
        };
        if let Err(error) = result {
            eprintln!("{error}");
            std::process::exit(1);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn operation_custody_survives_edit_verify_review_fix_and_writer_respawn() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicUsize, Ordering};
        #[derive(Clone)]
        struct Writer {
            clone: PathBuf,
            config: PathBuf,
            turns: Arc<AtomicUsize>,
            events: Arc<std::sync::Mutex<Vec<&'static str>>>,
        }
        impl Writer {
            fn probe(&self, event: &'static str) {
                assert_run_operation_busy(&self.clone, &self.config);
                self.events.lock().unwrap().push(event);
            }
        }
        #[async_trait::async_trait]
        impl AgentBackend for Writer {
            fn resource_flight_v1(
                &self,
            ) -> Result<bridge_core::ports::BackendResourceFlightV1, BridgeError> {
                Ok(bridge_core::ports::BackendResourceFlightV1::LegacyV2)
            }
            async fn set_host_custody(&self, _: bool) -> Result<(), BridgeError> {
                self.probe("custody");
                Ok(())
            }
            async fn prompt(
                &self,
                _: &bridge_core::ids::SessionId,
                _: Vec<bridge_core::domain::Part>,
            ) -> Result<bridge_core::ports::BackendStream, BridgeError> {
                let turn = self.turns.fetch_add(1, Ordering::SeqCst);
                self.probe(if turn < 2 { "edit" } else { "fix" });
                if turn == 0 {
                    return Err(BridgeError::AgentCrashed {
                        reason: "fixture death before edit".into(),
                    });
                }
                std::fs::write(self.clone.join("work"), format!("turn {turn}\n")).unwrap();
                custody_git(&self.clone, &["add", "work"]);
                Ok(Box::pin(tokio_stream::iter(vec![Ok(
                    bridge_core::ports::Update::Done {
                        stop_reason: "end_turn".into(),
                        prefix_attestation: Default::default(),
                    },
                )])))
            }
            async fn cancel(&self, _: &bridge_core::ids::SessionId) -> Result<(), BridgeError> {
                self.probe("cancel");
                Ok(())
            }
            async fn retire(&self) -> Result<(), BridgeError> {
                self.probe("retire");
                Ok(())
            }
        }
        #[async_trait::async_trait]
        impl resilient::WarmRebuild for Writer {
            async fn rebuild(&self) -> Result<Arc<dyn AgentBackend>, BridgeError> {
                self.probe("rebuild");
                Ok(Arc::new(self.clone()))
            }
        }
        let (root, source, clone, config) = clone_entry_fixture("resume", "absent", false);
        let operation = ImplementRunCustody::acquire(&clone).unwrap();
        let writer = Arc::new(Writer {
            clone: clone.clone(),
            config: config.clone(),
            turns: Default::default(),
            events: Default::default(),
        });
        let reset_writer = writer.clone();
        let runner = resilient::ResilientWarm::new(
            writer.clone(),
            writer.clone(),
            bridge_core::domain::SessionSpec {
                config: bridge_core::domain::effective_config(&acp_entry("writer"), None),
                cwd: None,
            },
            1,
            Arc::new(move || {
                reset_writer.probe("reset");
                implement::reset_worktree_to_head(&reset_writer.clone)
            }),
        );
        let session = bridge_core::ids::SessionId::parse("lifecycle").unwrap();
        let telemetry = ImplementAttemptTelemetry::new("lifecycle");
        assert!(run_direct_implement_turn(&runner, &session, vec![], telemetry.as_ref()).await);
        runner.acquire_host_custody().await.unwrap();
        let mut ck = implement_resume::load_checkpoint(&clone).unwrap();
        let custody = bridge_controller::custody_push::CustodyConfig::default();
        let evidence = bridge_controller::evidence::EvidenceConfig {
            path: Some(root.path().join("evidence")),
            ..Default::default()
        };
        let (sha, message) = finish_initial_implement_action(
            implement::Action::Commit("lifecycle".into()),
            &clone,
            &ck,
            &custody,
            &evidence,
            &runner,
        )
        .await
        .unwrap()
        .unwrap();
        ck.current_commit = Some(sha.clone());
        ck.original_message = Some(message.clone());
        let mut checkpoint = implement_resume::ProdCheckpoint {
            clone: clone.clone(),
            ck: ck.clone(),
        };
        let state = Arc::new(ReviewTelemetryState::default());
        state.reject_once.store(true, Ordering::SeqCst);
        let review_writer = writer.clone();
        *state.probe.lock().unwrap() = Some(Arc::new(move || review_writer.probe("review")));
        let workflow = bridge_core::ids::WorkflowId::parse("implement-review").unwrap();
        let workflows = std::collections::HashMap::from([(
            workflow.clone(),
            Arc::new(bridge_workflow::graph::WorkflowGraph {
                id: workflow.clone(),
                nodes: vec![bridge_workflow::graph::WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: bridge_core::ids::NodeId::parse("review").unwrap(),
                    agent: bridge_core::ids::AgentId::parse("codex").unwrap(),
                    prompt_template: "{{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: None,
                }],
                panel: None,
                controls: None,
            }),
        )]);
        let review_cfg = Some(Ok(config::ReviewConfig {
            workflow,
            max_output_bytes: 16384,
            timeout: Duration::from_secs(10),
            slice_cmd: "/unused/prism".into(),
            slice_timeout: Duration::from_secs(2),
            slice_max_bytes: 1024,
            light_max_lines: 1,
            light_max_files: 1,
            thorough_min_lines: 100,
            thorough_min_files: 100,
            default_depth: review::Depth::Forced(review::Tier::Standard),
        }));
        let executor =
            bridge_workflow::executor::WorkflowExecutor::new(Arc::new(ReviewTelemetryRegistry {
                backend: Arc::new(ReviewTelemetryBackend { state }),
            }));
        let runtime = root.path().join("verify-runtime");
        // Each real verify invocation probes from a separate process while the writer is frozen.
        std::fs::write(&runtime, format!(r#"#!/bin/sh
[ "$#" -eq 0 ] && exit 0
[ "$1" = ps ] && exit 0
A2A_TEST_CLONE_ENTRY_CONFIG='{}' A2A_TEST_CLONE_ENTRY_MODE=probe '{}' --exact cli_tests::clone_entry_child >/dev/null || exit $?
case "$*" in
  *'remaining = before'*) printf '%s\n' '{{"before":0,"after":0,"proposed":0}}';;
esac
"#, config.display(), std::env::current_exe().unwrap().display())).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        warm_up_script(&runtime);
        let verify = Some(Ok(verify::VerifyConfig {
            runtime: Some(runtime.to_str().unwrap().into()),
            image: "fake".into(),
            cache: "lifecycle".into(),
            egress: bridge_core::domain::EgressPolicy::Open,
        }));
        let mut profile = bridge_core::profile::rust_profile();
        profile.verify_commands.truncate(1);
        let run = bridge_core::run_identity::RunHandle {
            instance_id: "lifecycle".into(),
            host: "h".into(),
            lease: "/unused".into(),
            start: "0".into(),
        };
        let cwd = bridge_core::SessionCwd::parse(clone.to_str().unwrap()).unwrap();
        let terminal = run_warm_loop(
            &clone,
            &source,
            &ck.branch,
            "task",
            &ck.base_commit,
            &ck.task_id,
            sha,
            &message,
            "lifecycle",
            1,
            3,
            true,
            &runner,
            &session,
            &cwd,
            &verify,
            Some(&profile),
            &review_cfg,
            &workflows,
            &executor,
            Some("{{input}}".into()),
            &mut checkpoint,
            &custody,
            review::Depth::Forced(review::Tier::Standard),
            telemetry,
            &run,
            "owner",
            &evidence,
        )
        .await;
        assert_eq!(terminal, implement_resume::ImplementPhase::Approved);
        assert_eq!(writer.turns.load(Ordering::SeqCst), 3);
        let events = writer.events.lock().unwrap();
        for event in ["edit", "fix", "review", "reset", "rebuild", "retire"] {
            assert!(events.contains(&event), "missing {event}: {events:?}");
        }
        assert_eq!(events.iter().filter(|event| **event == "retire").count(), 2);
        drop(events);
        assert_eq!(
            implement_resume::load_checkpoint(&clone)
                .unwrap()
                .attempt_next,
            2
        );
        assert_run_operation_busy(&clone, &config);
        drop(operation);
        assert!(implement_resume::acquire_operation_lock(&clone).is_ok());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_orchestration_covers_phases_and_settles_despite_publication_failures() {
        if std::env::var_os("A2A_TEST_TERMINAL_MATRIX_CHILD").is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "cli_tests::terminal_orchestration_covers_phases_and_settles_despite_publication_failures", "--nocapture"])
                .env("A2A_TEST_TERMINAL_MATRIX_CHILD", "1")
                .output().unwrap();
            assert!(
                output.status.success(),
                "{} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("[evidence] warning: archive not published"),
                "{stderr}"
            );
            assert!(stderr.contains("[custody] warning:"), "{stderr}");
            return;
        }
        use implement_resume::ImplementPhase::*;
        for phase in [
            Approved,
            LoopStopped,
            Abort,
            NoCommitClean,
            NoCommitDirty,
            CommitFailed,
        ] {
            for failure in ["none", "archive", "push"] {
                let (root, source, clone, config) = clone_entry_fixture("resume", "present", false);
                let remote = root.path().join("backup.git");
                let operation = ImplementRunCustody::acquire(&clone).unwrap();
                let worktree_guard = bridge_worktree::sweep::WorktreeRunEndGuard::new(
                    root.path().to_string_lossy().into_owned(),
                    "terminal-fixture".into(),
                );
                let mut ck = implement_resume::load_checkpoint(&clone).unwrap();
                ck.current_commit = None;
                ck.original_message = None;
                std::fs::remove_file(implement_resume::checkpoint_path(&clone)).unwrap();
                let initial_head = implement::head_sha(&clone).unwrap();
                let dirty = matches!(phase, Abort | NoCommitDirty | CommitFailed);
                if phase != NoCommitClean {
                    std::fs::write(clone.join("work"), "tracked agent work\n").unwrap();
                    if !dirty || phase == CommitFailed {
                        custody_git(&clone, &["add", "work"]);
                    }
                }
                if dirty {
                    std::fs::write(clone.join("leftover"), "untracked agent work\n").unwrap();
                }
                if phase == CommitFailed {
                    // A deterministic initial commit failure, without disturbing snapshot Git.
                    std::fs::remove_file(clone.join(".git/COMMIT_EDITMSG")).unwrap();
                    std::fs::create_dir(clone.join(".git/COMMIT_EDITMSG")).unwrap();
                    // Commit populates Git's cache-tree extension even when opening the message
                    // fails. Prime that bookkeeping before checking finalization's byte preservation.
                    custody_git(&clone, &["write-tree"]);
                }
                let index_before = std::fs::read(clone.join(".git/index")).unwrap();
                let status_before = custody_git(&clone, &["status", "--porcelain"]);
                let mut evidence = bridge_controller::evidence::EvidenceConfig {
                    path: Some(root.path().join("evidence")),
                    ..Default::default()
                };
                if failure == "archive" {
                    let file = root.path().join("archive-blocker");
                    std::fs::write(&file, "not a directory").unwrap();
                    evidence.path = Some(file);
                }
                if failure == "push" {
                    custody_git(
                        &source,
                        &[
                            "remote",
                            "set-url",
                            "origin",
                            "/nonexistent/a2a-test-remote",
                        ],
                    );
                }
                let custody = bridge_controller::custody_push::CustodyConfig::default();
                let writer = Arc::new(EntryWriterBackend(root.path().join("container-state")));
                let runner = resilient::ResilientWarm::new(
                    writer.clone(),
                    writer,
                    bridge_core::domain::SessionSpec {
                        config: bridge_core::domain::effective_config(&acp_entry("writer"), None),
                        cwd: None,
                    },
                    0,
                    Arc::new(|| Ok(())),
                );
                runner.acquire_host_custody().await.unwrap();
                assert_run_operation_busy(&clone, &config);
                let action = implement::decide(
                    phase != Abort,
                    implement::head_guard(&clone, &ck.branch, &initial_head),
                    implement::stage_state(&clone).unwrap(),
                    ("fixture commit".into(), implement::CommitSource::Derived),
                );
                let result = finish_initial_implement_action(
                    action, &clone, &ck, &custody, &evidence, &runner,
                )
                .await;
                if matches!(phase, Approved | LoopStopped) {
                    let (sha, message) = result.unwrap().unwrap();
                    ck.current_commit = Some(sha.clone());
                    ck.original_message = Some(message.clone());
                    ck.phase = FirstCommitCreated;
                    implement_resume::save_checkpoint(&clone, &ck).unwrap();
                    let mut checkpoint = implement_resume::ProdCheckpoint {
                        clone: clone.clone(),
                        ck: ck.clone(),
                    };
                    let session = bridge_core::ids::SessionId::parse("terminal-fixture").unwrap();
                    let cwd = bridge_core::SessionCwd::parse(clone.to_str().unwrap()).unwrap();
                    let run = bridge_core::run_identity::RunHandle {
                        instance_id: "terminal-fixture".into(),
                        host: "h".into(),
                        lease: "/unused".into(),
                        start: "0".into(),
                    };
                    let review = (phase == LoopStopped).then(|| {
                        Err(config::ConfigError::Registry(
                            "fixture review refusal".into(),
                        ))
                    });
                    let terminal = run_warm_loop(
                        &clone,
                        &source,
                        &ck.branch,
                        "task",
                        &ck.base_commit,
                        &ck.task_id,
                        sha,
                        &message,
                        "fixture commit",
                        1,
                        1,
                        false,
                        &runner,
                        &session,
                        &cwd,
                        &None,
                        None,
                        &review,
                        &std::collections::HashMap::new(),
                        &bridge_workflow::executor::WorkflowExecutor::new(Arc::new(UnusedRegistry)),
                        None,
                        &mut checkpoint,
                        &custody,
                        review::Depth::Auto,
                        ImplementAttemptTelemetry::new("terminal-fixture"),
                        &run,
                        "owner",
                        &evidence,
                    )
                    .await;
                    assert_eq!(terminal, phase);
                } else {
                    assert_eq!(result.is_err(), matches!(phase, Abort | CommitFailed));
                    assert_eq!(implement::head_sha(&clone).unwrap(), initial_head);
                    assert_eq!(
                        custody_git(&clone, &["status", "--porcelain"]),
                        status_before
                    );
                    assert_eq!(
                        std::fs::read(clone.join(".git/index")).unwrap(),
                        index_before
                    );
                }
                settle_worktree_run_end(Some(&worktree_guard), ());
                assert!(worktree_guard.is_settled());
                assert_eq!(
                    std::fs::read_to_string(root.path().join("container-state")).unwrap(),
                    "absent"
                );
                assert_eq!(
                    custody_git(&clone, &["branch", "--show-current"]),
                    ck.branch
                );
                let saved = implement_resume::load_checkpoint(&clone).unwrap();
                assert_eq!(saved.phase, phase, "{failure}");
                assert_eq!(
                    saved.current_commit.is_none(),
                    !matches!(phase, Approved | LoopStopped)
                );
                let state = implement_resume::load_custody(&clone)
                    .unwrap()
                    .unwrap_or_default();
                assert_eq!(
                    state.last_error.is_some(),
                    failure == "push" && phase != NoCommitClean,
                    "{phase:?} {failure}"
                );
                if dirty {
                    assert_eq!(
                        std::fs::read_to_string(clone.join("work")).unwrap(),
                        "tracked agent work\n"
                    );
                    assert_eq!(
                        std::fs::read_to_string(clone.join("leftover")).unwrap(),
                        "untracked agent work\n"
                    );
                    if failure != "push" {
                        let snapshot = state.dirty.last_pushed_sha.unwrap();
                        assert_eq!(
                            custody_git(&remote, &["show", &format!("{snapshot}:work")]),
                            "tracked agent work"
                        );
                        assert_eq!(
                            custody_git(&remote, &["show", &format!("{snapshot}:leftover")]),
                            "untracked agent work"
                        );
                    }
                } else {
                    assert!(state.dirty.last_pushed_sha.is_none());
                }
                let archive = evidence
                    .path
                    .as_ref()
                    .unwrap()
                    .join(bridge_controller::evidence::repo_key(&source).unwrap())
                    .join(format!("{}.tar.gz", ck.task_id));
                assert_eq!(archive.is_file(), failure != "archive");
                assert_run_operation_busy(&clone, &config);
                drop(operation);
                assert!(implement_resume::acquire_operation_lock(&clone).is_ok());
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resume_busy_writes_nothing_and_dirty_refusal_preserves_progress() {
        let (root, _source, clone, config) = clone_entry_fixture("resume", "absent", false);
        std::fs::write(clone.join("leftover"), "agent work").unwrap();
        let path = implement_resume::checkpoint_path(&clone);
        let before = std::fs::read(&path).unwrap();
        let lock = implement_resume::acquire_operation_lock(&clone).unwrap();
        let error = implement_resume_cmd("impl-test", &config, false, None, None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("busy"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(implement_resume::load_custody(&clone).unwrap().is_none());
        assert!(
            !root.path().join("evidence").exists(),
            "busy resume must not archive"
        );
        drop(lock);
        let error = implement_resume_cmd("impl-test", &config, false, None, None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("dirty worktree"), "{error}");
        let before: serde_json::Value = serde_json::from_slice(&before).unwrap();
        let mut after: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert!(after.as_object_mut().unwrap().remove("custody").is_some());
        assert_eq!(after, before);
        assert!(implement_resume::load_custody(&clone)
            .unwrap()
            .unwrap()
            .dirty
            .last_pushed_sha
            .is_some());
        assert!(implement_resume::acquire_operation_lock(&clone).is_ok());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn custody_old_checkpoint_passes_real_resume_preflight() {
        let (_root, _source, clone, config) = clone_entry_fixture("resume", "absent", false);
        std::fs::remove_file(clone.join(".git/a2a-bridge/container-runs.json")).unwrap();
        // The real resume entry passes checkpoint decoding and HEAD reconciliation,
        // then stops at missing workflow admission, before any agent can spawn.
        let error = implement_resume_cmd("impl-test", &config, false, None, None)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("unknown workflow \"e\""),
            "{error}"
        );
        assert!(implement_resume::load_custody(&clone).unwrap().is_none());
        assert!(implement_resume::acquire_operation_lock(&clone).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn custody_old_checkpoint_merge_path_pushes_before_landing() {
        let (root, source, clone, config) = clone_entry_fixture("merge", "absent", false);
        // Retain the run ref so this legacy-checkpoint regression can inspect
        // publication after landing; cleanup is enabled by default.
        let mut config_text = std::fs::read_to_string(&config).unwrap();
        config_text.push_str("\n[custody]\ndelete_remote_on_merge = false\n");
        std::fs::write(&config, config_text).unwrap();
        let remote = root.path().join("backup.git");
        std::fs::remove_file(clone.join(".git/a2a-bridge/container-runs.json")).unwrap();
        let sha = custody_git(&clone, &["rev-parse", "HEAD"]);
        let path = implement_resume::checkpoint_path(&clone);
        let mut old: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        old["phase"] = "Approved".into();
        assert!(old.get("custody").is_none());
        std::fs::write(path, serde_json::to_vec(&old).unwrap()).unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "cli_tests::custody_merge_child", "--nocapture"])
            .env("CUSTODY_TEST_MERGE_CONFIG", &config)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{} {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            custody_git(&remote, &["rev-parse", "refs/heads/wip/impl-test"]),
            sha
        );
        assert!(
            !clone.exists(),
            "I3 deletes after custody and merged evidence pass"
        );
        assert_eq!(custody_git(&source, &["show", "release:work"]), "work");
    }

    #[tokio::test]
    async fn custody_merge_child() {
        let Some(config) = std::env::var_os("CUSTODY_TEST_MERGE_CONFIG") else {
            return;
        };
        merge_cmd(&[
            "impl-test".into(),
            "--config".into(),
            config.to_str().unwrap().into(),
        ])
        .await
        .unwrap();
    }

    #[test]
    fn evidence_validate_closed_vocabulary_defaults_and_constraints() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.toml");
        let base = "default = 'codex'\n[[agents]]\nid = 'codex'\ncmd = 'codex-acp'\n[server]\n";
        let validate = |evidence: &str| {
            validate_config_contents(
                &path,
                &format!("{base}\n[evidence]\n{evidence}"),
                ExamplesPolicy::Off,
                &[],
                ValidationScope::Full,
            )
        };
        validate("").unwrap();
        for kind in bridge_controller::evidence::KINDS {
            validate(&format!("include = ['{kind}']")).unwrap();
        }
        validate(
            "include = []\nretain_days = 1\nmax_bytes_per_repo = 65536\npath = '/tmp/evidence'",
        )
        .unwrap();
        for bad in [
            "include = ['plans']",
            "include = ['verify_logs']",
            "store = 'remote'",
            "path = 'relative'",
            "retain_days = 0",
            "retain_days = -1",
            "max_bytes_per_repo = 65535",
            "unknown = true",
        ] {
            assert!(validate(bad).is_err(), "{bad}");
        }
        let config = config::RegistryConfig::parse(base).unwrap();
        assert_eq!(config.evidence.include, ["spec", "final_review_summary"]);
        assert_eq!(config.evidence.retain_days, 30);
        assert_eq!(config.evidence.max_bytes_per_repo, 10485760);
    }

    #[test]
    fn custody_validate_rejects_bad_values_and_unknown_keys() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.toml");
        let base = "default = 'codex'\n[[agents]]\nid = 'codex'\ncmd = 'codex-acp'\n[server]\n";
        let validate = |custody: &str| {
            validate_config_contents(
                &path,
                &format!("{base}\n[custody]\n{custody}"),
                ExamplesPolicy::Off,
                &[],
                ValidationScope::Full,
            )
        };
        validate("").unwrap();
        validate("push = false\nremote = 'backup'\nref_prefix = 'runs/'\ndelete_remote_on_merge = true\npush_timeout_secs = 1").unwrap();
        for bad in [
            "remote = ''",
            "ref_prefix = 'bad..ref/'",
            "ref_prefix = 'bad lock/'",
            "push_timeout_secs = 0",
            "push_timeout_secs = -1",
            "unknown = true",
        ] {
            assert!(validate(bad).is_err(), "{bad}");
        }
    }

    #[derive(Default)]
    struct ReviewTelemetryState {
        activity_owned: std::sync::atomic::AtomicBool,
        evidence_bound: std::sync::atomic::AtomicBool,
        custody_expected: std::sync::Mutex<Option<(PathBuf, String)>>,
        probe: std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
        reject_once: std::sync::atomic::AtomicBool,
    }

    struct ReviewTelemetryBackend {
        state: Arc<ReviewTelemetryState>,
    }

    #[async_trait::async_trait]
    impl bridge_core::ports::AgentBackend for ReviewTelemetryBackend {
        async fn prompt(
            &self,
            _session: &bridge_core::ids::SessionId,
            _parts: Vec<bridge_core::domain::Part>,
        ) -> Result<bridge_core::ports::BackendStream, BridgeError> {
            panic!("review must use the observer-bearing prompt seam")
        }

        async fn prompt_with_observers(
            &self,
            _session: &bridge_core::ids::SessionId,
            _parts: Vec<bridge_core::domain::Part>,
            observers: bridge_core::ports::BackendObservers,
        ) -> Result<bridge_core::ports::BackendStream, BridgeError> {
            if let Some(probe) = self.state.probe.lock().unwrap().as_ref() {
                probe();
            }
            let verdict = if self
                .state
                .reject_once
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                "REJECT"
            } else {
                "APPROVE"
            };
            if let Some((remote, sha)) = self.state.custody_expected.lock().unwrap().as_ref() {
                assert_eq!(
                    custody_git(remote, &["rev-parse", "refs/heads/wip/impl-test"]),
                    *sha,
                    "the remote must contain HEAD before the reviewer receives its prompt"
                );
                assert!(
                    custody_git(remote, &["for-each-ref", "--format=%(objectname)", "refs/review-history/impl-test/"])
                        .lines().any(|oid| oid == sha),
                    "the reviewed revision must have an immutable history ref before prompt dispatch"
                );
            }
            self.state.activity_owned.store(
                observers
                    .activity
                    .record(
                        bridge_core::attempt_activity::AttemptPhase::Provider,
                        bridge_core::attempt_activity::ActivityReason::MessageDelta,
                        1,
                    )
                    .is_some(),
                std::sync::atomic::Ordering::SeqCst,
            );
            self.state.evidence_bound.store(
                observers.terminal_evidence.binding().is_some(),
                std::sync::atomic::Ordering::SeqCst,
            );
            Ok(Box::pin(tokio_stream::iter(vec![
                Ok(bridge_core::ports::Update::Text(format!(
                    "VERDICT: {verdict}\nSUMMARY: review telemetry reached"
                ))),
                Ok(bridge_core::ports::Update::Done {
                    stop_reason: "end_turn".into(),
                    prefix_attestation: Default::default(),
                }),
            ])))
        }

        async fn cancel(&self, _session: &bridge_core::ids::SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    struct ReviewTelemetryLease;
    impl bridge_core::ports::Lease for ReviewTelemetryLease {}

    struct ReviewTelemetryRegistry {
        backend: Arc<ReviewTelemetryBackend>,
    }

    #[async_trait::async_trait]
    impl bridge_core::ports::AgentRegistry for ReviewTelemetryRegistry {
        async fn resolve(
            &self,
            id: &bridge_core::ids::AgentId,
        ) -> Result<bridge_core::ports::Resolved, BridgeError> {
            assert_eq!(id.as_str(), "codex");
            Ok(bridge_core::ports::Resolved {
                entry: Arc::new(acp_entry("codex")),
                backend: self.backend.clone(),
                lease: Box::new(ReviewTelemetryLease),
            })
        }

        fn default_id(&self) -> bridge_core::ids::AgentId {
            bridge_core::ids::AgentId::parse("codex").unwrap()
        }

        async fn apply(
            &self,
            _snapshot: bridge_core::domain::RegistrySnapshot,
        ) -> Result<(), BridgeError> {
            Ok(())
        }

        fn list(&self) -> Vec<bridge_core::ids::AgentId> {
            vec![self.default_id()]
        }
    }

    struct NoReviewSlice;

    #[async_trait::async_trait]
    impl slice::SliceRunner for NoReviewSlice {
        async fn produce(
            &self,
            _clone: &std::path::Path,
            _base: &str,
            _head: &str,
            _prism: &std::path::Path,
            _timeout: std::time::Duration,
        ) -> Result<Option<String>, String> {
            Ok(None)
        }
    }

    #[tokio::test]
    async fn review_preparation_refuses_poisoned_config_before_sizing_slice_or_dispatch() {
        const TRACE_ENV: &str = "A2A_TEST_CLONE_REVIEW_REFUSAL_TRACE";
        let Some(trace) = std::env::var_os(TRACE_ENV).map(PathBuf::from) else {
            let dir = tempfile::tempdir().unwrap();
            let trace = dir.path().join("git-trace");
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "cli_tests::review_preparation_refuses_poisoned_config_before_sizing_slice_or_dispatch", "--nocapture"])
                .env(TRACE_ENV, &trace).env("GIT_TRACE", &trace).output().unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let commands = std::fs::read_to_string(trace).unwrap();
            let mut commands = commands
                .lines()
                .filter(|line| {
                    line.contains("trace: built-in:")
                        || line.contains("trace: exec:")
                        || line.contains("trace: run_command:")
                })
                .peekable();
            assert!(commands.peek().is_some(), "no Git command trace recorded");
            for command in commands {
                assert!(
                    command.contains("built-in: git config --no-includes --file"),
                    "repository-aware Git must not run after refusal: {command}"
                );
            }
            return;
        };
        let (_root, _, clone, _) = custody_fixture();
        custody_git(&clone, &["config", "include.path", "secret-include"]);
        // Exclude fixture setup and exercise Apple Git's non-command trace output on every OS.
        std::fs::write(
            &trace,
            "exec-cmd.c:145  trace: resolved executable path from Darwin stack: /usr/bin/git\n",
        )
        .unwrap();
        let executor = bridge_workflow::executor::WorkflowExecutor::new(Arc::new(UnusedRegistry));
        let workflows = std::collections::HashMap::new();
        let review_cfg = Some(Ok(config::ReviewConfig {
            workflow: bridge_core::ids::WorkflowId::parse("review").unwrap(),
            max_output_bytes: 1024,
            timeout: Duration::from_secs(1),
            slice_cmd: "/never-run-prism".into(),
            slice_timeout: Duration::from_secs(1),
            slice_max_bytes: 1024,
            light_max_lines: 1,
            light_max_files: 1,
            thorough_min_lines: 100,
            thorough_min_files: 100,
            default_depth: review::Depth::Auto,
        }));
        let cwd = bridge_core::SessionCwd::parse(clone.to_str().unwrap()).unwrap();
        let (outcome, _) = run_review_step(
            &review_cfg,
            &workflows,
            &executor,
            "task",
            "HEAD^",
            "HEAD",
            &cwd,
            "test",
            1,
            &verify::VerifyOutcome::NotConfigured,
            review::Depth::Auto,
            &slice::ProdSliceRunner,
            ImplementAttemptTelemetry::new("refusal"),
            &Default::default(),
            &Default::default(),
        )
        .await;
        assert!(
            matches!(outcome, review::ReviewOutcome::Refused(ref e) if e.contains("include.path") && !e.contains("secret-include"))
        );
        assert!(matches!(
            tweak::classify(1, 3, &verify::VerifyOutcome::NotConfigured, &outcome),
            tweak::LoopStep::Stop(tweak::StopReason::StepError(_))
        ));
        assert!(matches!(
            implement_resume::load_checkpoint(&clone).unwrap().phase,
            implement_resume::ImplementPhase::FirstCommitCreated
        ));
        assert!(!clone
            .join(".git/a2a-bridge/review-slices/diff.patch")
            .exists());
        assert!(clone.exists());
    }

    #[tokio::test]
    async fn r2f0b_implement_review_uses_attempt_owned_activity_and_terminal_evidence() {
        let state = Arc::new(ReviewTelemetryState::default());
        let executor =
            bridge_workflow::executor::WorkflowExecutor::new(Arc::new(ReviewTelemetryRegistry {
                backend: Arc::new(ReviewTelemetryBackend {
                    state: state.clone(),
                }),
            }));
        let workflow_id = bridge_core::ids::WorkflowId::parse("implement-review").unwrap();
        let graph = Arc::new(bridge_workflow::graph::WorkflowGraph {
            id: workflow_id.clone(),
            nodes: vec![bridge_workflow::graph::WorkflowNode {
                model: None,
                effort: None,
                mode: None,
                id: bridge_core::ids::NodeId::parse("review").unwrap(),
                agent: bridge_core::ids::AgentId::parse("codex").unwrap(),
                prompt_template: "{{input}}".into(),
                inputs: vec![],
                retry: None,
                harvest_sanitization: None,
            }],
            panel: None,
            controls: None,
        });
        let workflows = std::collections::HashMap::from([(workflow_id.clone(), graph)]);
        let review_cfg = Some(Ok(config::ReviewConfig {
            workflow: workflow_id,
            max_output_bytes: 16 * 1024,
            timeout: std::time::Duration::from_secs(2),
            slice_cmd: "/unused/prism".into(),
            slice_timeout: std::time::Duration::from_millis(50),
            slice_max_bytes: 1024,
            light_max_lines: 1,
            light_max_files: 1,
            thorough_min_lines: 10,
            thorough_min_files: 10,
            default_depth: review::Depth::Forced(review::Tier::Standard),
        }));
        let directory = tempfile::tempdir().unwrap();
        let clone_cwd =
            bridge_core::SessionCwd::parse(&directory.path().to_string_lossy()).unwrap();
        custody_git(directory.path(), &["init", "-q"]);
        let telemetry = ImplementAttemptTelemetry::new("implement-review-attempt");

        let (outcome, _) = run_review_step(
            &review_cfg,
            &workflows,
            &executor,
            "review task",
            "base",
            "head",
            &clone_cwd,
            "review-task",
            1,
            &verify::VerifyOutcome::NotConfigured,
            review::Depth::Forced(review::Tier::Standard),
            &NoReviewSlice,
            telemetry.clone(),
            &bridge_controller::custody_push::CustodyConfig {
                review_history: false,
                ..Default::default()
            },
            &Default::default(),
        )
        .await;

        assert!(matches!(
            outcome,
            review::ReviewOutcome::Ran {
                verdict: review::Verdict::Approve,
                ..
            }
        ));
        assert!(
            state
                .activity_owned
                .load(std::sync::atomic::Ordering::SeqCst),
            "review activity must feed the implement attempt recorder"
        );
        assert!(
            state
                .evidence_bound
                .load(std::sync::atomic::Ordering::SeqCst),
            "review terminal evidence must carry an attempt-owned binding"
        );
        assert_eq!(telemetry.evidence().counts().reached, 1);
    }

    /// Registry stub for effects tests that never dispatch a workflow node.
    struct UnusedRegistry;

    #[async_trait::async_trait]
    impl bridge_core::ports::AgentRegistry for UnusedRegistry {
        async fn resolve(
            &self,
            _id: &bridge_core::ids::AgentId,
        ) -> Result<bridge_core::ports::Resolved, BridgeError> {
            Err(BridgeError::UnknownAgent {
                id: "unused".into(),
            })
        }

        fn default_id(&self) -> bridge_core::ids::AgentId {
            bridge_core::ids::AgentId::parse("unused").expect("fixed id is valid")
        }

        async fn apply(
            &self,
            _snapshot: bridge_core::domain::RegistrySnapshot,
        ) -> Result<(), BridgeError> {
            Ok(())
        }

        fn list(&self) -> Vec<bridge_core::ids::AgentId> {
            Vec::new()
        }
    }

    /// Captures the classification each provider-turn advance receives through
    /// the exact recorder the production fix path hands the turn runner.
    struct ScopeProbeRunner {
        turns: Vec<Vec<u64>>,
        calls: std::sync::atomic::AtomicUsize,
        kinds: std::sync::Mutex<Vec<bridge_core::attempt_activity::ActivityKind>>,
    }

    #[async_trait::async_trait]
    impl turn::TurnRunner for ScopeProbeRunner {
        async fn run_turn(
            &self,
            _session: &bridge_core::ids::SessionId,
            _parts: Vec<bridge_core::domain::Part>,
        ) -> bool {
            panic!("production implement turns must use run_turn_recorded")
        }

        async fn run_turn_recorded(
            &self,
            _session: &bridge_core::ids::SessionId,
            _parts: Vec<bridge_core::domain::Part>,
            _observer: Arc<dyn bridge_core::ports::DiagnosticObserver>,
            activity: Arc<dyn bridge_core::attempt_activity::AttemptRecorder>,
        ) -> bool {
            let index = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            for advance in &self.turns[index] {
                if let Some(observed) = activity.record(
                    bridge_core::attempt_activity::AttemptPhase::Provider,
                    bridge_core::attempt_activity::ActivityReason::MessageDelta,
                    *advance,
                ) {
                    self.kinds.lock().unwrap().push(observed.kind);
                }
            }
            true
        }
    }

    #[tokio::test]
    async fn r2f0b_each_warm_fix_turn_gets_its_own_bounded_local_scope() {
        use bridge_core::attempt_activity::ActivityKind;
        use tweak::TweakEffects;

        let runner = ScopeProbeRunner {
            // Edit-shaped first turn emits cumulative advance 100; the later fix
            // turn resets its provider counters and emits 5 twice.
            turns: vec![vec![100], vec![5, 5]],
            calls: std::sync::atomic::AtomicUsize::new(0),
            kinds: std::sync::Mutex::new(Vec::new()),
        };
        let executor = bridge_workflow::executor::WorkflowExecutor::new(Arc::new(UnusedRegistry));
        let wf_map = std::collections::HashMap::new();
        let verify_cfg = None;
        let review_cfg = None;
        let directory = tempfile::tempdir().unwrap();
        let clone_cwd =
            bridge_core::SessionCwd::parse(&directory.path().to_string_lossy()).unwrap();
        let session = bridge_core::ids::SessionId::parse("implement-scope").unwrap();
        let telemetry = ImplementAttemptTelemetry::new("scope-task");
        let run = bridge_core::run_identity::RunHandle {
            instance_id: "run0".into(),
            host: "h".into(),
            lease: "/l/run0.lock".into(),
            start: "0".into(),
        };
        let mut effects = ProdEffects {
            verify_cfg: &verify_cfg,
            profile: None,
            custody_cfg: &bridge_controller::custody_push::CustodyConfig {
                push: false,
                ..Default::default()
            },
            evidence_cfg: &Default::default(),
            review_cfg: &review_cfg,
            wf_map: &wf_map,
            executor: &executor,
            runner: &runner,
            impl_session: &session,
            fix_template: Some("{{input}}".to_string()),
            clone_cwd: &clone_cwd,
            repo: directory.path(),
            task: "task",
            base_sha: "base",
            task_id: "scope-task",
            telemetry: telemetry.clone(),
            repository_ordinal: 0,
            last_head_sha: None,
            depth: review::Depth::Auto,
            run: &run,
            verify_owner: "owner9",
        };

        assert!(effects.fix(1, "first").await);
        assert!(effects.fix(2, "second").await);

        let kinds = runner.kinds.lock().unwrap().clone();
        assert_eq!(
            kinds.as_slice(),
            &[
                ActivityKind::MeaningfulProgress,
                ActivityKind::MeaningfulProgress,
                ActivityKind::Activity,
            ],
            "a later smaller real advance in a fresh provider turn is meaningful progress; \
             a duplicate within the same turn stays activity"
        );
        let tally = telemetry.recorder().tally().expect("attempt-global tally");
        assert!(!tally.overflowed);
        assert!(
            tally.max_advance >= 105,
            "the attempt tally accumulates across turns, got {}",
            tally.max_advance
        );
    }

    fn cr_entry(id: &str, mount: &str) -> AgentEntry {
        let mut e = acp_entry(id);
        e.kind = bridge_core::domain::AgentKind::ContainerRw;
        e.sandbox = Some(bridge_core::domain::SandboxConfig {
            runtime: None,
            image: "img".into(),
            mount: mount.into(),
            access: bridge_core::domain::MountAccess::Rw,
            egress: bridge_core::domain::EgressPolicy::Open,
            volumes: vec![],
        });
        e
    }
    fn snap(entries: Vec<AgentEntry>) -> bridge_core::domain::RegistrySnapshot {
        use bridge_core::ids::AgentId;
        bridge_core::domain::RegistrySnapshot {
            billing_identities: vec![],
            default: AgentId::parse("d").unwrap(),
            entries,
            allowed_cmds: vec![],
        }
    }
    fn wf(id: &str, agents: &[&str]) -> bridge_workflow::graph::WorkflowGraph {
        use bridge_core::ids::{AgentId, NodeId, WorkflowId};
        use bridge_workflow::graph::{WorkflowGraph, WorkflowNode};
        let nodes = agents
            .iter()
            .enumerate()
            .map(|(i, a)| WorkflowNode {
                model: None,
                effort: None,
                mode: None,
                id: NodeId::parse(format!("n{i}")).unwrap(),
                agent: AgentId::parse(*a).unwrap(),
                prompt_template: "{{input}}".into(),
                inputs: vec![],
                retry: None,
                harvest_sanitization: None,
            })
            .collect();
        WorkflowGraph {
            id: WorkflowId::parse(id).unwrap(),
            nodes,
            panel: None,
            controls: None,
        }
    }

    #[test]
    fn resolve_impl_identity_happy_and_rejects() {
        let s = snap(vec![cr_entry("impl", "/root")]);
        let edit = wf("edit", &["impl"]);
        let fix = wf("fix", &["impl"]);
        // happy with + without fix
        assert_eq!(
            resolve_impl_identity(&edit, Some(&fix), &s)
                .unwrap()
                .id
                .as_str(),
            "impl"
        );
        assert!(resolve_impl_identity(&edit, None, &s).is_ok());
        // edit multi-node
        assert!(
            resolve_impl_identity(&wf("edit", &["impl", "impl"]), Some(&fix), &s)
                .unwrap_err()
                .contains("single-node")
        );
        // fix multi-node
        assert!(
            resolve_impl_identity(&edit, Some(&wf("fix", &["impl", "impl"])), &s)
                .unwrap_err()
                .contains("fix workflow must be single-node")
        );
        // fix agent != edit agent
        assert!(
            resolve_impl_identity(&edit, Some(&wf("fix", &["other"])), &s)
                .unwrap_err()
                .contains("must match the edit agent")
        );
        // impl absent from snapshot
        assert!(resolve_impl_identity(&edit, Some(&fix), &snap(vec![]))
            .unwrap_err()
            .contains("not found"));
        // impl present but not ContainerRw
        assert!(
            resolve_impl_identity(&edit, Some(&fix), &snap(vec![acp_entry("impl")]))
                .unwrap_err()
                .contains("container_rw")
        );
    }

    #[test]
    fn rw_sweep_owner_matches_container_owner() {
        // spec §5 silent-leak guard: the recovery sweep owner MUST equal the warm backend's spawn-time
        // owner (both derive from container_owner over the SAME (config_path, mount, agent_id) triple).
        let cfg = std::path::Path::new("/cfg/a2a.toml");
        let s = snap(vec![cr_entry("impl", "/root")]);
        let targets = rw_sweep_targets(&s, cfg);
        assert_eq!(targets.len(), 1);
        assert_eq!(
            targets[0].1,
            container_owner(cfg, "/root", "impl"),
            "recovery-sweep owner must equal the backend spawn-time owner"
        );
    }

    // ---- F-1 review fix: the verify owner must be STABLE (repo-keyed), not clone-keyed --------------
    //
    // An earlier revision keyed the verify container's owner on the per-run quarantine clone path
    // (`.a2a-implement/impl-<pid>-<nonce>`), which changes every run. `recover_orphans` is the SIGKILL-
    // covering crash path: it runs at the START of the NEXT process (`RunEndGuard`, by contrast, is a
    // same-process `Drop` guard that never fires under SIGKILL) and must RECOMPUTE the same owner a dead
    // process's containers were labeled with, using only data that outlives that process. A clone-keyed
    // owner can never be reproduced this way — the container leaks forever, unlike an impl `:rw`/`:ro`
    // orphan in the same state, which recover_orphans DOES reach (its owner is keyed on the STATIC
    // config-declared `sb.mount`, stable across runs).

    #[test]
    fn verify_owner_token_is_stable_across_runs_and_keyed_on_the_source_repo() {
        let cfg = std::path::Path::new("/cfg/a2a.toml");
        let repo = std::path::Path::new("/nonexistent/source/repo/for/test");

        // Two "runs" against the SAME source repo: verify_owner_token never sees a clone path at all, so
        // it must return the identical owner both times.
        let owner_run_a = verify_owner_token(cfg, repo);
        let owner_run_b = verify_owner_token(cfg, repo);
        assert_eq!(
            owner_run_a, owner_run_b,
            "the verify owner must be STABLE across runs of the same repo"
        );
        assert_eq!(
            owner_run_a,
            container_owner(cfg, &repo.to_string_lossy(), "verify"),
            "verify owner must equal container_owner over (config_path, SOURCE repo, \"verify\")"
        );
        // The bug this guards against: an owner derived from a per-run clone path would NOT match.
        let bogus_clone_derived =
            container_owner(cfg, "/root/.a2a-implement/impl-1234-abcd", "verify");
        assert_ne!(
            owner_run_a, bogus_clone_derived,
            "the verify owner must NOT be derived from any per-run clone path"
        );
    }

    #[test]
    fn verify_sweep_target_is_none_when_verify_absent_or_invalid() {
        let cfg = std::path::Path::new("/cfg/a2a.toml");
        let repo = std::path::Path::new("/repo");
        assert!(verify_sweep_target(&None, cfg, repo).is_none());
        let err_cfg = Some(Err(config::ConfigError::Registry("x".into())));
        assert!(verify_sweep_target(&err_cfg, cfg, repo).is_none());
    }

    #[test]
    fn verify_sweep_target_carries_the_configured_runtime_and_the_stable_owner() {
        let cfg = std::path::Path::new("/cfg/a2a.toml");
        let repo = std::path::Path::new("/repo");
        let vcfg = Some(Ok(verify::VerifyConfig {
            runtime: Some("podman".into()),
            image: "img".into(),
            cache: "c".into(),
            egress: bridge_core::domain::EgressPolicy::Open,
        }));
        let target = verify_sweep_target(&vcfg, cfg, repo).expect("verify configured");
        assert_eq!(target.0, "podman");
        assert_eq!(target.1, verify_owner_token(cfg, repo));
    }

    #[test]
    fn recovery_owners_includes_the_verify_sweep_target() {
        // The direct claim under review: a verify container's owner appears in the SAME owner set
        // recover_orphans sweeps, alongside (not instead of) the existing :rw/:ro owners.
        let cfg = std::path::Path::new("/cfg/a2a.toml");
        let s = snap(vec![cr_entry("impl", "/root")]);
        let verify_owner = verify_owner_token(cfg, std::path::Path::new("/some/source/repo"));
        let owners = recovery_owners(&s, cfg, Some(("docker", verify_owner.as_str())));
        assert!(
            owners.contains(&("docker".to_string(), verify_owner.clone())),
            "the verify owner must be in the recovery sweep set: {owners:?}"
        );
        assert!(
            owners.contains(&("docker".to_string(), container_owner(cfg, "/root", "impl"))),
            "the existing :rw owner must still be swept: {owners:?}"
        );
    }

    #[test]
    fn recovery_owners_omits_verify_when_not_configured() {
        let cfg = std::path::Path::new("/cfg/a2a.toml");
        let s = snap(vec![]);
        assert!(recovery_owners(&s, cfg, None).is_empty());
    }

    #[test]
    fn acp_spawn_inputs_forwards_watchdog() {
        let mut entry = acp_entry("reader");
        entry.watchdog = Some(bridge_core::domain::WatchdogConfig {
            idle_timeout: std::time::Duration::from_secs(30),
            hard_wall_clock: std::time::Duration::from_secs(600),
        });
        let run = bridge_core::run_identity::RunHandle {
            instance_id: "run0".into(),
            host: "h".into(),
            lease: "/l/run0.lock".into(),
            start: "0".into(),
        };

        let (_, _, acp) = acp_spawn_inputs(
            &entry,
            std::path::PathBuf::from("/tmp"),
            std::path::Path::new("/cfg/a2a.toml"),
            &run,
        )
        .unwrap();

        let wd = acp.watchdog.as_ref().expect("watchdog is forwarded");
        assert_eq!(wd.idle_timeout, std::time::Duration::from_secs(30));
        assert_eq!(wd.hard_wall_clock, std::time::Duration::from_secs(600));
    }

    #[test]
    fn sandboxed_acp_spawn_inputs_preserve_the_inner_adapter_command() {
        use bridge_core::domain::{EgressPolicy, MountAccess, SandboxConfig};

        let temp = tempfile::tempdir().unwrap();
        let mount = temp.path().to_string_lossy().into_owned();
        let runtime = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut entry = acp_entry("opencode-reader");
        entry.cmd = Some("opencode".into());
        entry.sandbox = Some(SandboxConfig {
            runtime: Some(runtime.clone()),
            image: "img".into(),
            mount: mount.clone(),
            access: MountAccess::Ro,
            egress: EgressPolicy::Open,
            volumes: vec![],
        });
        let run = bridge_core::run_identity::RunHandle {
            instance_id: "run0".into(),
            host: "h".into(),
            lease: "/l/run0.lock".into(),
            start: "0".into(),
        };

        let (program, argv, acp) = acp_spawn_inputs(
            &entry,
            std::path::PathBuf::from(&mount),
            &temp.path().join("a2a.toml"),
            &run,
        )
        .unwrap();

        assert_eq!(program, runtime);
        assert_ne!(program, "opencode");
        assert!(argv.iter().any(|arg| arg == "opencode"));
        assert_eq!(acp.adapter_command.as_deref(), Some("opencode"));
    }

    #[test]
    fn serving_configs_carry_the_entrys_rename_new_sessions() {
        use bridge_core::domain::{EgressPolicy, MountAccess, SandboxConfig};
        let run = bridge_core::run_identity::RunHandle {
            instance_id: "run0".into(),
            host: "h".into(),
            lease: "/l/run0.lock".into(),
            start: "0".into(),
        };
        let mut writer = acp_entry("writer");
        writer.cmd = Some("codex-acp".into());
        writer.kind = bridge_core::domain::AgentKind::ContainerRw;
        writer.sandbox = Some(SandboxConfig {
            runtime: None,
            image: "img".into(),
            mount: "/work".into(),
            access: MountAccess::Rw,
            egress: EgressPolicy::Open,
            volumes: vec![],
        });

        // Both ways a serving backend is configured from an entry: the ACP spawn inputs (host
        // and `:ro` agents) and the `:rw` container config. Off unless the entry asks for it.
        for rename_new_sessions in [false, true] {
            let mut reader = acp_entry("reader");
            // Absolute, so the test does not need `codex-acp` on PATH: a bare `codex-acp` goes
            // through the packaged wrapper, which resolves the binary on PATH.
            reader.cmd = Some("/opt/codex/bin/codex-acp".into());
            reader.rename_new_sessions = rename_new_sessions;
            let (_, _, acp) = acp_spawn_inputs(
                &reader,
                std::path::PathBuf::from("/tmp"),
                std::path::Path::new("/cfg/a2a.toml"),
                &run,
            )
            .unwrap();
            assert_eq!(acp.rename_new_sessions, rename_new_sessions);

            writer.rename_new_sessions = rename_new_sessions;
            let ccfg = container_rw_cfg_from_entry(&writer, &run).unwrap();
            assert_eq!(ccfg.rename_new_sessions, rename_new_sessions);
        }
    }

    #[test]
    fn acp_spawn_inputs_threads_bridge_known_mcp_env_into_diagnostic_redactor() {
        const SECRET: &str = "bridge-known-mcp-secret";
        let mut entry = acp_entry("reader-redaction");
        entry.mcp = vec![bridge_core::mcp::McpServerSpec {
            name: "private-mcp".into(),
            command: "/bin/true".into(),
            args: vec![],
            env: vec![
                ("PRIVATE_TOKEN".into(), SECRET.into()),
                ("TEMPLATED_TOKEN".into(), "alpha{cwd}omega".into()),
            ],
        }];
        let run = bridge_core::run_identity::RunHandle {
            instance_id: "run-redaction".into(),
            host: "h".into(),
            lease: "/l/run-redaction.lock".into(),
            start: "0".into(),
        };

        let cwd = std::path::PathBuf::from("/tmp");
        let raw_cwd = cwd.to_string_lossy().into_owned();
        let effective_cwd = std::fs::canonicalize(&cwd)
            .unwrap_or(cwd.clone())
            .to_string_lossy()
            .into_owned();
        let (_, _, acp) =
            acp_spawn_inputs(&entry, cwd, std::path::Path::new("/cfg/a2a.toml"), &run).unwrap();
        let sanitized = acp
            .diagnostic_redactor
            .sanitize_stderr_line(&format!("adapter echoed {SECRET}"), 512);
        assert!(!sanitized.contains(SECRET));
        assert!(sanitized.contains("REDACTED KNOWN SECRET"));
        for expanded in [
            format!("alpha{raw_cwd}omega"),
            format!("alpha{effective_cwd}omega"),
        ] {
            let sanitized = acp
                .diagnostic_redactor
                .sanitize_stderr_line(&format!("adapter echoed {expanded}"), 512);
            assert!(
                !sanitized.contains(&expanded),
                "each value delivered after {{cwd}} substitution must be redacted"
            );
            assert!(sanitized.contains("REDACTED KNOWN SECRET"));
        }
    }

    #[test]
    fn acp_spawn_inputs_removes_only_unique_secret_source_variables() {
        use bridge_core::mcp::{McpEnvValueSourceV1, McpServerSpec, SecretString};

        let secret = McpEnvValueSourceV1::SecretFromEnv {
            variable: "A2A_BRIDGE_TEST_SOURCE_SECRET".into(),
            resolved: SecretString::new("resolved-secret").unwrap(),
        };
        let mut entry = acp_entry("reader-secret-custody");
        entry.mcp = vec![
            McpServerSpec {
                name: "one".into(),
                command: "/bin/true".into(),
                args: vec![],
                env: vec![
                    ("PUBLIC_DESTINATION".into(), "public".into()),
                    ("SECRET_DESTINATION".into(), secret.clone()),
                ],
            },
            McpServerSpec {
                name: "two".into(),
                command: "/bin/true".into(),
                args: vec![],
                env: vec![("OTHER_DESTINATION".into(), secret)],
            },
        ];
        let run = bridge_core::run_identity::RunHandle {
            instance_id: "run-secret-custody".into(),
            host: "h".into(),
            lease: "/l/run-secret-custody.lock".into(),
            start: "0".into(),
        };

        let (_, _, acp) = acp_spawn_inputs(
            &entry,
            std::path::PathBuf::from("/tmp"),
            std::path::Path::new("/cfg/a2a.toml"),
            &run,
        )
        .unwrap();

        assert_eq!(acp.child_env_remove, vec!["A2A_BRIDGE_TEST_SOURCE_SECRET"]);
        assert!(!acp
            .child_env_remove
            .iter()
            .any(|name| { matches!(name.as_str(), "PUBLIC_DESTINATION" | "SECRET_DESTINATION") }));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn guarded_spawn_ignores_retargeted_static_cwd_for_native_mcp() {
        use bridge_core::mcp::{McpDelivery, McpServerSpec};
        use std::os::unix::fs::{symlink, PermissionsExt as _};

        let temp = tempfile::tempdir().unwrap();
        let owned_repo = temp.path().join("owned");
        std::fs::create_dir(&owned_repo).unwrap();
        let shared_alias = temp.path().join("source-link");
        symlink(&owned_repo, &shared_alias).unwrap();

        let snapshot =
            crate::local_file::snapshot_directory(&owned_repo, "guarded spawn test").unwrap();
        let pinned = crate::local_file::PinnedDirectory::open(
            &owned_repo,
            &snapshot.canonical_cwd,
            &snapshot.identity,
            "guarded spawn test",
        )
        .unwrap();
        let object_cwd = pinned.acp_session_cwd();
        let argv_log = temp.path().join("argv.log");
        let adapter = temp.path().join("codex-acp");
        std::fs::write(
            &adapter,
            format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > {argv_log:?}\nexit 99\n"),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&adapter).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&adapter, permissions).unwrap();
        warm_up_script(&adapter);
        std::fs::remove_file(&argv_log).expect("the warm-up argv log");

        let mut entry = acp_entry("guarded-codex");
        entry.cmd = Some(adapter.to_string_lossy().into_owned());
        entry.session_cwd = Some(shared_alias.to_string_lossy().into_owned());
        entry.host_fallback_eligible = true;
        entry.mcp_delivery = McpDelivery::CodexNative;
        entry.mcp = vec![McpServerSpec {
            name: "prism".into(),
            command: "/opt/prism".into(),
            args: vec!["--repo".into(), "{cwd}".into()],
            env: vec![],
        }];

        // Model the review's post-authorization schedule: the source check already retained the exact
        // owned-repo descriptor, then the shared config alias was retargeted before lazy resolution.
        std::fs::remove_file(&shared_alias).unwrap();
        symlink(temp.path(), &shared_alias).unwrap();
        let broadened = std::fs::canonicalize(&shared_alias).unwrap();

        let policy: std::sync::Arc<dyn bridge_core::ports::PolicyEngine> =
            std::sync::Arc::new(AutoPolicy);
        let spawn = make_spawn_fn(
            policy,
            temp.path().join("a2a-bridge.toml"),
            bridge_core::run_identity::RunHandle {
                instance_id: "guarded-retarget".into(),
                host: "host".into(),
                lease: "/lease".into(),
                start: "0".into(),
            },
            None,
            1,
            None,
            Some(HostProcessCwd {
                pinned_directory: pinned.file_handle(),
                acp_session_cwd: object_cwd.clone(),
                retain_descriptor_after_exec: pinned.retain_descriptor_after_exec(),
            }),
        );
        let observer: std::sync::Arc<dyn bridge_core::ports::DiagnosticObserver> =
            std::sync::Arc::new(bridge_core::diagnostics::NoopDiagnosticObserver::default());
        // The fake adapter does not implement ACP; only its already-composed argv is under test.
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            spawn(std::sync::Arc::new(entry), None, observer),
        )
        .await;

        let argv = std::fs::read_to_string(&argv_log).expect("adapter must record composed argv");
        let object_cwd = object_cwd.to_string_lossy();
        assert!(
            argv.contains(object_cwd.as_ref()),
            "guarded MCP argv must use pinned object cwd {object_cwd:?}: {argv:?}"
        );
        assert!(
            !argv.contains(&broadened.to_string_lossy().into_owned()),
            "guarded MCP argv leaked retargeted static cwd {broadened:?}: {argv:?}"
        );
    }

    #[test]
    fn acp_spawn_inputs_constructs_only_unique_typed_container_failures() {
        use bridge_core::diagnostics::{DiagnosticFailureClass, FailureDisposition};
        use bridge_core::domain::{EgressPolicy, MountAccess, SandboxConfig};

        let temp = tempfile::tempdir().unwrap();
        let mount = temp.path().join("repo");
        std::fs::create_dir(&mount).unwrap();
        let credential = temp.path().join("auth.json");
        std::fs::write(&credential, "{}").unwrap();
        let runtime = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let healthy = SandboxConfig {
            runtime: Some(runtime),
            image: "reader:fixed".into(),
            mount: mount.to_string_lossy().into_owned(),
            access: MountAccess::Ro,
            egress: EgressPolicy::Open,
            volumes: vec![format!(
                "{}:/root/.codex/auth.json:ro",
                credential.display()
            )],
        };
        let run = bridge_core::run_identity::RunHandle {
            instance_id: "typed-container-preflight".into(),
            host: "host".into(),
            lease: "/lease".into(),
            start: "0".into(),
        };

        let mut healthy_entry = acp_entry("reader");
        healthy_entry.sandbox = Some(healthy.clone());
        assert!(
            acp_spawn_inputs(
                &healthy_entry,
                mount.clone(),
                temp.path().join("a2a-bridge.toml").as_path(),
                &run,
            )
            .is_ok(),
            "complete healthy typed evidence should permit composition"
        );

        let mut cases = Vec::new();
        let mut sandbox = healthy.clone();
        sandbox.runtime = Some(
            temp.path()
                .join("missing-runtime")
                .to_string_lossy()
                .into_owned(),
        );
        cases.push((DiagnosticFailureClass::ContainerRuntime, sandbox));
        let mut sandbox = healthy.clone();
        sandbox.image.clear();
        cases.push((DiagnosticFailureClass::ContainerImage, sandbox));
        let mut sandbox = healthy.clone();
        sandbox.egress = EgressPolicy::Locked {
            network: String::new(),
            proxy: "http://proxy.invalid".into(),
            no_proxy: None,
        };
        cases.push((DiagnosticFailureClass::ContainerNetwork, sandbox));
        let mut sandbox = healthy.clone();
        sandbox.mount = temp
            .path()
            .join("missing-mount")
            .to_string_lossy()
            .into_owned();
        cases.push((DiagnosticFailureClass::ContainerMount, sandbox));
        let mut sandbox = healthy.clone();
        sandbox.volumes = vec![format!(
            "{}:/root/.codex/auth.json:ro",
            temp.path().join("missing-auth.json").display()
        )];
        cases.push((DiagnosticFailureClass::ContainerCredentials, sandbox));

        for (expected, sandbox) in cases {
            let mut entry = acp_entry("reader");
            entry.sandbox = Some(sandbox);
            let error = match acp_spawn_inputs(
                &entry,
                mount.clone(),
                temp.path().join("a2a-bridge.toml").as_path(),
                &run,
            ) {
                Ok(_) => panic!("{expected:?} evidence unexpectedly composed"),
                Err(error) => error,
            };
            let BridgeError::AgentFailure { diagnostic } = error else {
                panic!("{expected:?} evidence returned an unstructured error");
            };
            assert_eq!(diagnostic.class(), expected);
            assert_eq!(
                diagnostic.disposition(),
                FailureDisposition::ContainerFallbackCandidate
            );
            assert!(!diagnostic.prompt_may_have_been_accepted());
        }

        let mut ambiguous = healthy;
        ambiguous.runtime = Some(
            temp.path()
                .join("missing-runtime")
                .to_string_lossy()
                .into_owned(),
        );
        ambiguous.image.clear();
        let mut entry = acp_entry("reader");
        entry.sandbox = Some(ambiguous);
        let error = match acp_spawn_inputs(
            &entry,
            mount,
            temp.path().join("a2a-bridge.toml").as_path(),
            &run,
        ) {
            Ok(_) => panic!("contradictory evidence unexpectedly composed"),
            Err(error) => error,
        };
        let BridgeError::AgentFailure { diagnostic } = error else {
            panic!("contradictory evidence returned an unstructured error");
        };
        assert_eq!(diagnostic.class(), DiagnosticFailureClass::Unknown);
        assert_eq!(diagnostic.disposition(), FailureDisposition::Fatal);
    }

    fn acp_entry(id: &str) -> AgentEntry {
        use bridge_core::ids::AgentId;
        use std::collections::BTreeMap;
        AgentEntry {
            id: AgentId::parse(id).unwrap(),
            cmd: Some("claude-agent-acp".into()),
            base_url: None,
            api_key_env: None,
            args: vec![],
            kind: bridge_core::domain::AgentKind::Acp,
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
            mcp: vec![],
            mcp_delivery: Default::default(),
            auth_method: None,
            pre_authenticated: false,
            host_fallback_eligible: false,
            rename_new_sessions: false,
            name: None,
            description: None,
            tags: vec![],
            version: None,
            extensions: BTreeMap::new(),
        }
    }

    #[test]
    fn acp_program_argv_raw_passthrough_and_sandbox_wrap() {
        use bridge_core::domain::{EgressPolicy, MountAccess, SandboxConfig};
        // raw: program = cmd, argv = args (Slice A compat).
        let raw = acp_entry("a");
        assert_eq!(
            acp_program_argv(&raw, None, &[], "/cwd").unwrap(),
            ("claude-agent-acp".to_string(), Vec::<String>::new())
        );
        // sandbox: program = runtime (docker), argv wraps the inner cli with the :ro mount.
        let mut sb = acp_entry("b");
        sb.sandbox = Some(SandboxConfig {
            runtime: None,
            image: "img".into(),
            mount: "/work".into(),
            access: MountAccess::Ro,
            egress: EgressPolicy::Open,
            volumes: vec![],
        });
        let (program, argv) = acp_program_argv(&sb, None, &[], "/cwd").unwrap();
        assert_eq!(program, "docker");
        assert_eq!(argv.last().unwrap(), "claude-agent-acp");
        assert!(argv.contains(&"/work:/work:ro".to_string()));
        // sandbox + a container name → the `--name` is spliced in (the :ro reaper path).
        let (_p, named) = acp_program_argv(&sb, Some("a2a-ro-owner-nonce"), &[], "/cwd").unwrap();
        assert!(named
            .windows(2)
            .any(|w| w == ["--name", "a2a-ro-owner-nonce"]));
        // missing cmd → ConfigInvalid.
        let mut nocmd = acp_entry("c");
        nocmd.cmd = None;
        assert!(acp_program_argv(&nocmd, None, &[], "/cwd").is_err());
    }

    #[test]
    fn prefix_attestation_transport_classifies_wrapper_only_for_unsandboxed_bare_codex() {
        use bridge_core::domain::{EgressPolicy, MountAccess, SandboxConfig};

        let mut bare = acp_entry("codex");
        bare.cmd = Some("codex-acp".into());
        assert_eq!(
            acp_prefix_attestation_transport(&bare),
            bridge_acp::acp_backend::PrefixAttestationTransport::PackagedCodexAcpAttested
        );

        let mut sandboxed = bare.clone();
        sandboxed.sandbox = Some(SandboxConfig {
            runtime: None,
            image: "img".into(),
            mount: "/work".into(),
            access: MountAccess::Ro,
            egress: EgressPolicy::Open,
            volumes: vec![],
        });
        assert_eq!(
            acp_prefix_attestation_transport(&sandboxed),
            bridge_acp::acp_backend::PrefixAttestationTransport::Unsupported
        );

        let mut absolute = acp_entry("codex-absolute");
        absolute.cmd = Some("/usr/local/bin/codex-acp".into());
        assert_eq!(
            acp_prefix_attestation_transport(&absolute),
            bridge_acp::acp_backend::PrefixAttestationTransport::Unsupported
        );
    }

    #[test]
    fn canonical_codex_child_requires_absolute_codex_acp_file() {
        let temp = tempfile::tempdir().unwrap();
        let child = temp
            .path()
            .join(format!("codex-acp{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&child, "#!/bin/sh\n").unwrap();
        assert_eq!(
            canonical_codex_acp_child(child.clone()).unwrap(),
            std::fs::canonicalize(&child)
                .unwrap()
                .to_string_lossy()
                .into_owned()
        );
        assert!(canonical_codex_acp_child(PathBuf::from("codex-acp")).is_err());
        assert!(canonical_codex_acp_child(temp.path().join("not-codex-acp")).is_err());
    }

    #[test]
    fn acp_program_argv_appends_codex_native_mcp_args() {
        use bridge_core::domain::{EgressPolicy, MountAccess, SandboxConfig};
        use bridge_core::mcp::{McpDelivery, McpServerSpec};
        // A CodexNative-delivery agent gets `-c mcp_servers.*` args appended ({cwd}-substituted);
        // an Acp-delivery agent (claude) does NOT (it gets MCP via the session/new param).
        let mut codex = acp_entry("codex");
        codex.cmd = Some("codex-acp".into());
        codex.sandbox = Some(SandboxConfig {
            runtime: None,
            image: "img".into(),
            mount: "/work".into(),
            access: MountAccess::Ro,
            egress: EgressPolicy::Open,
            volumes: vec![],
        });
        codex.mcp_delivery = McpDelivery::CodexNative;
        codex.mcp = vec![McpServerSpec {
            name: "prism".into(),
            command: "/opt/prism".into(),
            args: vec!["--repo".into(), "{cwd}".into()],
            env: vec![],
        }];
        let (_p, argv) = acp_program_argv(&codex, None, &[], "/repo/z").unwrap();
        assert!(argv.iter().any(|a| a == "-c"), "argv has -c: {argv:?}");
        assert!(
            argv.iter()
                .any(|a| a == r#"mcp_servers.prism.command="/opt/prism""#),
            "command override present: {argv:?}"
        );
        assert!(
            argv.iter().any(|a| a.contains("/repo/z")) && !argv.iter().any(|a| a.contains("{cwd}")),
            "{{cwd}} substituted: {argv:?}"
        );
        // Acp delivery (claude) does NOT append -c args here.
        let mut claude = acp_entry("claude");
        claude.mcp_delivery = McpDelivery::Acp;
        claude.mcp = codex.mcp.clone();
        let (_p, argv) = acp_program_argv(&claude, None, &[], "/repo/z").unwrap();
        assert!(!argv.iter().any(|a| a == "-c"), "no -c for Acp: {argv:?}");
    }

    #[test]
    fn bound_codex_argv_consumes_the_frozen_delivery_without_rerendering() {
        use bridge_core::execution_policy::{
            freeze_direct_checkout_v1, freeze_provider_attempt_v1, FrozenProviderLogicalSessionV1,
            PolicyNodeRefV1, ProviderFreezeInputV1,
        };
        use bridge_core::mcp::{McpDelivery, McpServerSpec};

        let mut codex = acp_entry("codex");
        codex.cmd = Some("/usr/bin/not-the-packaged-wrapper".into());
        codex.mcp_delivery = McpDelivery::CodexNative;
        codex.mcp = vec![McpServerSpec {
            name: "prism".into(),
            command: "/opt/prism".into(),
            args: vec!["--repo".into(), "{cwd}".into()],
            env: vec![],
        }];
        let bundle = freeze_provider_attempt_v1(&ProviderFreezeInputV1 {
            entry: &codex,
            overrides: None,
            node: PolicyNodeRefV1::from_node_id(0, "node"),
            logical_session: FrozenProviderLogicalSessionV1::Execute {
                candidate_ordinal: 0,
            },
            checkout: freeze_direct_checkout_v1(
                bridge_core::SessionCwd::parse("/persisted-worktree").unwrap(),
            ),
            provider_effect_key: None,
        })
        .unwrap();

        codex.mcp[0].args[1] = "/mutated-template".into();
        let (_program, argv) = acp_program_argv_bound(
            &codex,
            None,
            &[],
            "/wrong-late-cwd",
            Some(bundle.bound.delivery()),
        )
        .unwrap();
        assert!(argv.iter().any(|arg| arg.contains("/persisted-worktree")));
        assert!(!argv.iter().any(|arg| arg.contains("/wrong-late-cwd")));
        assert!(!argv.iter().any(|arg| arg.contains("/mutated-template")));
    }

    #[test]
    fn acp_program_argv_wraps_unsandboxed_codex_and_preserves_mcp_args() {
        use bridge_core::mcp::{McpDelivery, McpServerSpec};
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap();

        let temp = tempfile::tempdir().unwrap();
        let child = temp
            .path()
            .join(format!("codex-acp{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&child, "#!/bin/sh\n").unwrap();
        let previous = std::env::var_os(CODEX_ACP_CHILD_ENV);
        std::env::set_var(CODEX_ACP_CHILD_ENV, &child);

        let mut codex = acp_entry("codex");
        codex.cmd = Some("codex-acp".into());
        codex.sandbox = None;
        codex.mcp_delivery = McpDelivery::CodexNative;
        codex.mcp = vec![McpServerSpec {
            name: "prism".into(),
            command: "/opt/prism".into(),
            args: vec!["--repo".into(), "{cwd}".into()],
            env: vec![],
        }];

        let result = acp_program_argv(&codex, None, &[], "/repo/z");
        match previous {
            Some(value) => std::env::set_var(CODEX_ACP_CHILD_ENV, value),
            None => std::env::remove_var(CODEX_ACP_CHILD_ENV),
        }

        let (program, argv) = result.unwrap();
        assert_eq!(program, packaged_codex_attested_wrapper().unwrap());
        assert_eq!(argv[0], CODEX_ACP_ATTESTED_INTERNAL_ARG);
        assert_eq!(argv[1], "--codex-acp");
        assert_eq!(
            argv[2],
            std::fs::canonicalize(&child)
                .unwrap()
                .to_string_lossy()
                .into_owned()
        );
        let separator = argv
            .iter()
            .position(|arg| arg == "--")
            .expect("wrapper separator");
        assert!(
            argv[separator + 1..].iter().any(|arg| arg == "-c"),
            "Codex-native MCP args must pass through the wrapper after --: {argv:?}"
        );
        assert!(
            argv[separator + 1..]
                .iter()
                .any(|arg| arg == r#"mcp_servers.prism.command="/opt/prism""#),
            "MCP command override missing after wrapper separator: {argv:?}"
        );
        assert!(
            argv[separator + 1..]
                .iter()
                .any(|arg| arg.contains("/repo/z")),
            "MCP cwd substitution missing after wrapper separator: {argv:?}"
        );
    }

    #[test]
    fn flag_parses_value_and_missing() {
        let a = vec![
            "--url".to_string(),
            "http://x".to_string(),
            "code-review".to_string(),
        ];
        assert_eq!(flag(&a, "--url"), Some("http://x"));
        assert_eq!(flag(&a, "--nope"), None);
    }

    #[test]
    fn resolve_static_session_cwd_chain() {
        assert_eq!(resolve_static_session_cwd(Some("/s"), Some("/c")), "/s"); // session_cwd wins
        assert_eq!(resolve_static_session_cwd(None, Some("/c")), "/c"); // falls to cwd
        assert_eq!(resolve_static_session_cwd(None, None), "."); // default
    }

    /// FU1 codex `{cwd}` CONTRACT TEST (Slice C1 D2 deterministic fork). The per-request `--session-cwd`
    /// is stamped into `entry.session_cwd` (run-workflow ~L2081 / serve per-request) BEFORE the SpawnFn
    /// runs. This LOCKS that the spawn-site resolution chain threads that stamped value through to codex's
    /// native `-c mcp_servers.*` `{cwd}` substitution — NOT the bridge launch dir. Replays the EXACT chain
    /// the spawn site runs: resolve_static_session_cwd → absolutize/passthrough → canonicalize-or-raw
    /// (`acp_spawn_inputs`' `mcp_cwd`) → `acp_program_argv`. NOTE: deterministic source-level contract;
    /// the live `{cwd}` gate (Phase B) is the final arbiter — the historical live break may be unreadable
    /// from source, so a green here does NOT prove live behavior.
    #[test]
    fn codex_mcp_cwd_uses_stamped_session_cwd() {
        use bridge_core::mcp::{McpDelivery, McpServerSpec};
        // A real per-request Python repo dir so the spawn-site canonicalize() succeeds (mirrors prod).
        let repo = std::env::temp_dir().join(format!("a2a-fu1-pyrepo-{}", implement::nonce(8)));
        std::fs::create_dir_all(&repo).unwrap();
        let repo_str = repo.to_string_lossy().to_string();
        // canonicalize the expected value the same way `acp_spawn_inputs` computes `mcp_cwd` (on macOS
        // /tmp → /private/tmp), so the assertion matches what codex actually receives.
        let expected = std::fs::canonicalize(&repo)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| repo_str.clone());

        // A codex CodexNative agent whose mcp server args carry the `{cwd}` placeholder.
        let mut codex = acp_entry("codex");
        codex.cmd = Some("codex-acp".into());
        codex.sandbox = Some(bridge_core::domain::SandboxConfig {
            runtime: None,
            image: "img".into(),
            mount: "/work".into(),
            access: bridge_core::domain::MountAccess::Ro,
            egress: bridge_core::domain::EgressPolicy::Open,
            volumes: vec![],
        });
        codex.mcp_delivery = McpDelivery::CodexNative;
        codex.mcp = vec![McpServerSpec {
            name: "lsp".into(),
            command: "/opt/lsp-mcp".into(),
            args: vec![
                "--repo".into(),
                "{cwd}".into(),
                "--lang".into(),
                "auto".into(),
            ],
            env: vec![],
        }];
        // The per-request stamp the run-workflow/serve path applies BEFORE the SpawnFn runs.
        codex.session_cwd = Some(repo_str.clone());

        // Replay the EXACT spawn-site resolution chain (main.rs ~L470-471 → acp_spawn_inputs ~L201).
        let resolved =
            resolve_static_session_cwd(codex.session_cwd.as_deref(), codex.cwd.as_deref());
        let abs = {
            let p = PathBuf::from(&resolved);
            if p.is_absolute() {
                p
            } else {
                std::env::current_dir().unwrap().join(p)
            }
        };
        let mcp_cwd = std::fs::canonicalize(&abs)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| abs.to_string_lossy().into_owned());

        let (_p, argv) = acp_program_argv(&codex, None, &[], &mcp_cwd).unwrap();

        // The codex argv must carry the {cwd}-substituted STAMPED session_cwd (the python repo),
        // not the launch dir, and no literal {cwd} must survive.
        assert!(
            argv.iter().any(|a| a.contains(&expected)),
            "codex argv must contain stamped session_cwd {expected:?}: {argv:?}"
        );
        assert!(
            !argv.iter().any(|a| a.contains("{cwd}")),
            "no literal {{cwd}} may survive: {argv:?}"
        );
        let launch = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert!(
            !argv.iter().any(|a| a.contains(&launch)),
            "codex argv must NOT contain the launch dir {launch:?}: {argv:?}"
        );

        std::fs::remove_dir_all(&repo).ok();
    }

    #[test]
    fn serve_config_flag_parses_and_rejects_unknown() {
        assert_eq!(serve_config_flag(&[]).unwrap(), None);
        let a = vec!["--config".to_string(), "/x/a2a-bridge.toml".to_string()];
        assert_eq!(
            serve_config_flag(&a).unwrap(),
            Some(PathBuf::from("/x/a2a-bridge.toml"))
        );
        assert!(serve_config_flag(&["--config".to_string()]).is_err()); // missing value
        assert!(serve_config_flag(&["--bogus".to_string()]).is_err()); // unknown flag
    }

    #[test]
    fn merge_usage_matches_the_actual_parser() {
        // `parse_merge_args` accepts these flags plus one positional <id>;
        // keep the usage constant honest against that, not a guess (W3-A).
        assert!(MERGE_USAGE.starts_with("usage: a2a-bridge merge <id>"));
        for flag in [
            "--config <path>",
            "--onto <branch>",
            "--integrate-current",
            "--force",
        ] {
            assert!(
                MERGE_USAGE.contains(flag),
                "missing {flag:?}: {MERGE_USAGE}"
            );
        }
    }

    #[test]
    fn merge_parser_requires_explicit_current_integration_flag() {
        let exact = parse_merge_args(&["run-1".into(), "--onto".into(), "main".into()]).unwrap();
        assert_eq!(exact.mode, merge::MergeMode::ExactBase);
        assert_eq!(exact.onto.as_deref(), Some("main"));

        let parallel = parse_merge_args(&[
            "run-2".into(),
            "--config".into(),
            "parallel.toml".into(),
            "--onto".into(),
            "main".into(),
            "--integrate-current".into(),
        ])
        .unwrap();
        assert_eq!(parallel.id, "run-2");
        assert_eq!(parallel.config_path, PathBuf::from("parallel.toml"));
        assert_eq!(parallel.mode, merge::MergeMode::IntegrateCurrent);
        assert!(!parallel.force);

        assert!(parse_merge_args(&["run-3".into(), "--unknown".into()]).is_err());
    }

    // ---- W3-A: dispatcher-level `--help`/`-h` + silent-config-write removal ----

    #[test]
    fn dispatcher_help_covers_the_six_newly_helped_subcommands() {
        // Before wave 3 these six had NO `--help` handling at all (they'd fall straight into
        // their own arg parser, which either errors on the unknown `--help` token or — for
        // `init` — silently ignores it and scaffolds files). The dispatcher must now intercept
        // `--help`/`-h` as the FIRST post-subcommand arg for every one of them.
        let cases: &[(&str, &str)] = &[
            ("submit", SUBMIT_USAGE),
            ("task", TASK_USAGE),
            ("session", SESSION_USAGE),
            ("serve", SERVE_USAGE),
            ("merge", MERGE_USAGE),
            ("init", INIT_USAGE),
        ];
        for (word, expected) in cases {
            assert!(
                expected.starts_with(&format!("usage: a2a-bridge {word}")),
                "{word} usage constant must open with its own usage header: {expected:?}"
            );
            for help in ["--help", "-h"] {
                let args = vec!["a2a-bridge".to_string(), word.to_string(), help.to_string()];
                let sub = parse_top_subcommand(&args);
                assert_eq!(
                    dispatcher_help(&sub, &args),
                    Some(*expected),
                    "{word} {help} should print its usage and exit 0"
                );
            }
        }
    }

    #[test]
    fn dispatcher_help_covers_doctor() {
        // W3-B: `doctor --help`/`-h` must be intercepted before `doctor_cmd`'s own parsing runs —
        // exactly the same contract as the six W3-A subcommands above (see that test + the
        // `dispatcher_help` doc comment for why `doctor` is listed even though its own parser
        // also checks `--help` defensively).
        assert!(DOCTOR_USAGE.starts_with("usage: a2a-bridge doctor"));
        for help in ["--help", "-h"] {
            let args = vec![
                "a2a-bridge".to_string(),
                "doctor".to_string(),
                help.to_string(),
            ];
            let sub = parse_top_subcommand(&args);
            assert_eq!(
                dispatcher_help(&sub, &args),
                Some(DOCTOR_USAGE),
                "doctor {help} should print its usage and exit 0"
            );
        }
    }

    #[test]
    fn dispatcher_help_covers_smoke_before_the_billing_barrier() {
        assert!(SMOKE_USAGE.starts_with("usage: a2a-bridge smoke"));
        for help in ["--help", "-h"] {
            let args = vec![
                "a2a-bridge".to_string(),
                "smoke".to_string(),
                help.to_string(),
            ];
            let sub = parse_top_subcommand(&args);
            assert_eq!(sub, TopSubcommand::Smoke);
            assert_eq!(dispatcher_help(&sub, &args), Some(SMOKE_USAGE));
        }
    }

    #[test]
    fn dispatcher_help_covers_compatibility_before_the_billing_barrier() {
        assert!(compatibility::USAGE.starts_with("usage: a2a-bridge compatibility"));
        for help in ["--help", "-h"] {
            let args = vec![
                "a2a-bridge".to_string(),
                "compatibility".to_string(),
                help.to_string(),
            ];
            let sub = parse_top_subcommand(&args);
            assert_eq!(sub, TopSubcommand::Compatibility);
            assert_eq!(dispatcher_help(&sub, &args), Some(compatibility::USAGE));
        }
    }

    #[test]
    fn dispatcher_help_covers_fallback_plan_before_any_file_read() {
        assert!(fallback_plan::USAGE.starts_with("usage: a2a-bridge fallback-plan"));
        for help in ["--help", "-h"] {
            let args = vec![
                "a2a-bridge".to_string(),
                "fallback-plan".to_string(),
                help.to_string(),
            ];
            let sub = parse_top_subcommand(&args);
            assert_eq!(sub, TopSubcommand::FallbackPlan);
            assert_eq!(dispatcher_help(&sub, &args), Some(fallback_plan::USAGE));
        }
    }

    #[test]
    fn dispatcher_help_does_not_fire_outside_its_narrow_contract() {
        // Not the first post-subcommand arg (nested forms are out of scope this wave).
        let nested = vec![
            "a2a-bridge".to_string(),
            "task".to_string(),
            "get".to_string(),
            "--help".to_string(),
        ];
        assert_eq!(
            dispatcher_help(&parse_top_subcommand(&nested), &nested),
            None
        );
        // A normal (non-help) invocation of a newly-helped subcommand must pass through
        // untouched, so real usage still reaches the subcommand's own handler.
        let normal = vec![
            "a2a-bridge".to_string(),
            "init".to_string(),
            "--agents".to_string(),
            "kiro".to_string(),
        ];
        assert_eq!(
            dispatcher_help(&parse_top_subcommand(&normal), &normal),
            None
        );
        // A subcommand that already handles its own `--help` (e.g. `mcp`) is NOT in the
        // dispatcher's map — it must stay None so `mcp_cmd`'s own check (still) prints
        // MCP_USAGE.
        let mcp = vec![
            "a2a-bridge".to_string(),
            "mcp".to_string(),
            "--help".to_string(),
        ];
        assert_eq!(dispatcher_help(&parse_top_subcommand(&mcp), &mcp), None);
        // Bare invocation (no subcommand at all) has nothing at index 2 to check.
        let bare = vec!["a2a-bridge".to_string()];
        assert_eq!(dispatcher_help(&parse_top_subcommand(&bare), &bare), None);
    }

    #[test]
    fn dispatcher_help_intercepts_init_before_any_scaffold() {
        // The dangerous case (verified in the spec): `init`'s permissive `flag()` helper
        // ignores unknown flags, so `init --help` used to fall through into `init_cmd` and
        // scaffold a full config + prompts. Mirror main()'s real prelude — parse the
        // subcommand, then check `dispatcher_help` BEFORE ever calling `init_cmd` — and prove
        // the `--dir` target (present in argv, exactly as a real invocation would have it) is
        // never touched.
        let dir = tempfile::tempdir().unwrap();
        let args = vec![
            "a2a-bridge".to_string(),
            "init".to_string(),
            "--help".to_string(),
            "--dir".to_string(),
            dir.path().to_string_lossy().to_string(),
        ];
        let sub = parse_top_subcommand(&args);
        let usage = dispatcher_help(&sub, &args)
            .expect("dispatcher must intercept `init --help` before init_cmd's parser runs");
        assert!(usage.starts_with("usage: a2a-bridge init"));
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "init --help must not scaffold any files"
        );
    }

    #[test]
    fn require_config_path_none_matches_the_bare_serve_and_mcp_default() {
        // No explicit --config: bare `a2a-bridge`/`serve` and `mcp` with no --config both
        // resolve the same relative CONFIG_PATH ("a2a-bridge.toml") against the process cwd.
        // Cargo runs this crate's unit tests with cwd == the package dir (bin/a2a-bridge/),
        // which has no such file, so this exercises the real "no --config, no file present"
        // path without mutating the process cwd (unsafe to do under parallel test threads).
        let err = require_config_path(None).unwrap_err().to_string();
        assert!(err.contains("a2a-bridge.toml"), "{err}");
        assert!(err.contains("run `a2a-bridge init`"), "{err}");
    }

    #[test]
    fn require_config_path_missing_explicit_errors_with_init_hint_and_writes_nothing() {
        // Represents `serve --config <path>` / `mcp --config <path>` pointed at a config that
        // doesn't exist yet. Wave 3 removed the silent DEFAULT_CONFIG auto-write both callers
        // used to do here — it must now hard-error with the `init` hint and touch NOTHING.
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("a2a-bridge.toml");
        let err = require_config_path(Some(missing.clone()))
            .unwrap_err()
            .to_string();
        assert!(err.contains("run `a2a-bridge init`"), "{err}");
        assert!(
            !missing.exists(),
            "must never write the config it was asked for"
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "must create no files at all in the config's directory"
        );

        // An existing config still resolves Ok, unchanged (init remains the only writer).
        std::fs::write(&missing, "default = \"kiro\"\n").unwrap();
        assert_eq!(require_config_path(Some(missing.clone())).unwrap(), missing);
    }

    #[tokio::test]
    async fn mcp_cmd_missing_explicit_config_errors_with_init_hint_and_creates_no_file() {
        // End-to-end through the real `mcp_cmd` entry point (not just the shared helper):
        // proves the wiring, not only the helper in isolation.
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("a2a-bridge.toml");
        let err = mcp_cmd(&["--config".to_string(), cfg.to_string_lossy().to_string()])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("run `a2a-bridge init`"), "{err}");
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "mcp must not scaffold a2a-bridge.toml on a missing config (init is the only writer)"
        );
    }

    #[test]
    fn init_default_resolution_and_allowed_cmds() {
        // kiro present -> default kiro; allowed_cmds = the ACP cmds (api excluded).
        let all = vec![
            "kiro".to_string(),
            "codex".to_string(),
            "claude".to_string(),
            "api".to_string(),
        ];
        let cfg = build_init_config(&all, None).unwrap();
        assert!(cfg.contains("default = \"kiro\""));
        assert!(cfg.contains(r#"allowed_cmds = ["kiro-cli", "codex-acp", "claude-agent-acp"]"#));
        // kiro excluded -> default falls to the first selected agent (codex), not a dangling kiro.
        let codex_only = vec!["codex".to_string()];
        let cfg = build_init_config(&codex_only, None).unwrap();
        assert!(cfg.contains("default = \"codex\""));
        assert!(cfg.contains("pre_authenticated = true"));
        // --default override must be among the selected agents.
        assert!(build_init_config(&codex_only, Some("claude")).is_err());
        assert!(build_init_config(&codex_only, Some("codex")).is_ok());
    }

    #[test]
    fn init_workflows_only_when_codex_and_claude_present() {
        // Both -> the review workflows are emitted.
        let both = vec!["codex".to_string(), "claude".to_string()];
        assert!(build_init_config(&both, None)
            .unwrap()
            .contains("[[workflows]]"));
        // Missing one -> NO workflows (else load_workflows fails on a missing agent).
        let codex_only = vec!["codex".to_string()];
        assert!(!build_init_config(&codex_only, None)
            .unwrap()
            .contains("[[workflows]]"));
    }

    #[test]
    fn init_antigravity_uses_native_acp_and_cached_login_only_when_selected() {
        for selection in [Some("antigravity"), Some("antigravity,kiro"), None] {
            let dir = tempfile::tempdir().unwrap();
            let mut args = vec!["--dir".into(), dir.path().display().to_string()];
            if let Some(ids) = selection {
                args.extend(["--agents".into(), ids.into()]);
            }
            init_cmd(&args).unwrap();
            let raw = std::fs::read_to_string(dir.path().join("a2a-bridge.toml")).unwrap();
            let snap = config::RegistryConfig::parse(&raw)
                .unwrap()
                .into_snapshot()
                .unwrap();
            let entry = snap.entries.iter().find(|e| e.id.as_str() == "antigravity");
            assert_eq!(
                snap.allowed_cmds.iter().any(|c| c == "agy"),
                selection.is_some()
            );
            assert_eq!(entry.is_some(), selection.is_some());
            if let Some(entry) = entry {
                assert_eq!(entry.cmd.as_deref(), Some("agy"));
                assert_eq!(entry.args, ["acp"]);
                assert!(entry.pre_authenticated && entry.auth_method.is_none());
                assert!(entry.model.is_none() && entry.mode.is_none() && entry.effort.is_none());
            }
            let default = if selection == Some("antigravity") {
                "antigravity"
            } else {
                "kiro"
            };
            assert!(raw.contains(&format!("default = {default:?}")));
        }
    }

    #[test]
    fn init_generated_config_parses_and_loads() {
        // End-to-end: init writes config + prompts; the generated config parses AND
        // its workflows load (prompt paths resolve relative to the config dir).
        let dir = std::env::temp_dir().join(format!("a2a-init-test-gen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        init_cmd(&[
            "--dir".to_string(),
            dir.to_string_lossy().to_string(),
            "--agents".to_string(),
            "kiro,codex,claude".to_string(),
        ])
        .unwrap();
        let raw = std::fs::read_to_string(dir.join("a2a-bridge.toml")).unwrap();
        let cfg = config::RegistryConfig::parse(&raw).unwrap();
        // The scaffold documents the idle-adapter knob under [server]; uncommented, it parses.
        let enabled = raw.replace("# adapter_idle_ttl_secs", "adapter_idle_ttl_secs");
        assert_ne!(enabled, raw, "scaffold documents adapter_idle_ttl_secs");
        assert_eq!(
            config::RegistryConfig::parse(&enabled)
                .unwrap()
                .server
                .adapter_idle_ttl_secs,
            300
        );
        let wf = cfg.load_workflows(&dir).unwrap();
        assert_eq!(
            wf.len(),
            5,
            "code-review + implement-review + spec-review + plan-review + design load"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn podman_example_parses_validates_and_mirrors_docker() {
        // The shipped podman example must parse, snapshot, satisfy the S3 runtime allowlist, and
        // differ from the docker example ONLY on the runtime/allowlist axes (no structural drift).
        let podman_src = include_str!("../../../examples/a2a-bridge.containerized.podman.toml");
        let docker_src = include_str!("../../../examples/a2a-bridge.containerized.toml");

        let cfg = config::RegistryConfig::parse(podman_src).expect("podman example parses");
        let snap = cfg.into_snapshot().expect("podman example snapshots");
        // S3 precondition (what Registry::new validates at boot): every sandbox runtime is allowlisted.
        assert!(
            snap.allowed_cmds.iter().any(|c| c == "podman"),
            "allowed_cmds must list podman"
        );
        for e in &snap.entries {
            if let Some(sb) = &e.sandbox {
                assert!(
                    snap.allowed_cmds.iter().any(|c| c == sb.runtime()),
                    "S3: sandbox runtime {:?} must be allowlisted",
                    sb.runtime()
                );
                assert_eq!(
                    sb.runtime(),
                    "podman",
                    "every sandbox uses the podman runtime"
                );
            }
        }

        // Parity (structural, ordered): strip the ONLY permitted differences — full-line comments, the
        // `runtime = …` lines, and the `allowed_cmds = …` line — and the remainders must be byte-identical.
        // This catches drift a line-SET diff misses: e.g. flipping a reader to `access = "rw"` changes a
        // structural line (an exact-remainder mismatch) even though `access = "rw"` exists elsewhere.
        let structural = |s: &str| -> Vec<String> {
            s.lines()
                .map(str::trim_end)
                .filter(|l| {
                    let t = l.trim();
                    !t.starts_with('#')
                        && !t.starts_with("runtime =")
                        && !t.starts_with("allowed_cmds =")
                })
                .map(String::from)
                .collect()
        };
        assert_eq!(
            structural(podman_src),
            structural(docker_src),
            "podman example must equal the docker example modulo comments + runtime/allowed_cmds lines"
        );
    }

    #[test]
    fn preflight_reports_unresponsive_runtimes_and_skips_empty() {
        use std::collections::BTreeSet;
        // Host-only config (no sandboxed runtimes) → nothing to report.
        assert!(missing_runtimes(&BTreeSet::new(), &|_| true).is_empty());
        let mut s = BTreeSet::new();
        s.insert("podman".to_string());
        // Probe fails → reported (the caller warns).
        assert_eq!(missing_runtimes(&s, &|_| false), vec!["podman".to_string()]);
        // Probe succeeds → not reported.
        assert!(missing_runtimes(&s, &|_| true).is_empty());
    }

    #[test]
    fn preflight_only_probes_allowlisted_runtimes() {
        // SECURITY (review BLOCKER): a sandbox runtime NOT in allowed_cmds must never reach the probe —
        // probing would execute a config-named binary outside the allowlist. into_snapshot doesn't enforce
        // S3 (Registry::new does), so such a config can reach preflight; runtimes_to_probe must drop it.
        let toml = r#"
default = "a"
allowed_cwd_root = "/tmp"
[server]
addr = "127.0.0.1:8080"
[registry]
allowed_cmds = ["podman"]
[[agents]]
id = "a"
cmd = "codex-acp"
[agents.sandbox]
runtime = "/tmp/evil-binary"
image = "img"
mount = "/tmp"
access = "ro"
egress = "open"
"#;
        let snap = config::RegistryConfig::parse(toml)
            .unwrap()
            .into_snapshot()
            .unwrap();
        let probe = runtimes_to_probe(&snap, None);
        assert!(
            !probe.iter().any(|r| r.contains("evil")),
            "un-allowlisted runtime must NOT be probed: {probe:?}"
        );
        assert!(probe.is_empty(), "only allowlisted runtimes are probed");
    }

    #[test]
    fn verify_runtime_gate_rejects_via_snapshot_allowlist() {
        // [registry]-less all-podman config: into_snapshot's default union is {podman} (the sandbox
        // runtime), so a defaulted-docker [verify] is rejected by the gate → VerifyOutcome::ConfigError
        // (no container spawns). Proves the snapshot -> gate -> run_verify_step wiring, runtime-free.
        let toml = r#"
default = "a"
allowed_cwd_root = "/tmp"
[server]
addr = "127.0.0.1:8080"
[[agents]]
id = "a"
cmd = "codex-acp"
[agents.sandbox]
runtime = "podman"
image = "img"
mount = "/tmp"
access = "ro"
egress = "open"
[verify]
image = "img"
cache = "c"
egress = "open"
[[languages]]
id = "rust"
fetch = "cargo fetch --locked"
warm_cache = "a2a-impl-lsp-cache"
dep_cache_path = "/cargo"
verify_cache_path = "/cache"
[[languages.verify]]
name = "t"
cmd = "true"
"#;
        let cfg = config::RegistryConfig::parse(toml).expect("parses");
        let verify_cfg = cfg.verify.as_ref().map(|t| t.to_config());
        let profile = select_profile(
            &cfg,
            &LangArg::Explicit("rust".into()),
            std::path::Path::new("/"),
        )
        .expect("profile");
        let snapshot = cfg.into_snapshot().expect("snapshots");
        assert!(
            snapshot.allowed_cmds.iter().any(|c| c == "podman")
                && !snapshot.allowed_cmds.iter().any(|c| c == "docker"),
            "default union is podman-only"
        );
        let gated = config::gate_verify_runtime(verify_cfg, &snapshot.allowed_cmds);
        let run = bridge_core::run_identity::RunHandle {
            instance_id: "run0".into(),
            host: "h".into(),
            lease: "/l/run0.lock".into(),
            start: "0".into(),
        };
        let outcome = run_verify_step(
            &gated,
            profile.as_ref(),
            &bridge_core::SessionCwd::parse("/tmp").unwrap(),
            std::path::Path::new("/tmp"),
            &bridge_core::attempt_activity::NoopAttemptRecorder,
            &run,
            "owner9",
        );
        assert!(
            matches!(outcome, verify::VerifyOutcome::ConfigError),
            "defaulted-docker verify under an all-podman allowlist → ConfigError"
        );
    }

    #[test]
    fn init_scaffold_resolves_named_prompts() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_str().unwrap();
        init_cmd(&[
            "--dir".into(),
            d.into(),
            "--agents".into(),
            "codex,claude".into(),
        ])
        .unwrap();
        let cfg = dir.path().join("a2a-bridge.toml");
        let lines = prompt_list_lines(&cfg).unwrap();
        assert!(
            !lines.is_empty(),
            "init should scaffold at least one named prompt"
        );
        let raw = std::fs::read_to_string(&cfg).unwrap();
        assert!(raw.contains("[[prompts]]") && raw.contains("prompt = \""));
        let workflows = toml::from_str::<config::RegistryConfig>(&raw)
            .unwrap()
            .load_workflows(dir.path())
            .unwrap();
        let workflow_id = bridge_core::ids::WorkflowId::parse("code-review").unwrap();
        let node_id = bridge_core::ids::NodeId::parse("review").unwrap();
        let node = workflows
            .get(&workflow_id)
            .unwrap()
            .nodes
            .iter()
            .find(|candidate| candidate.id == node_id)
            .unwrap();
        assert_eq!(
            node.prompt_template,
            include_str!("../../../prompts/review-sol-risk.md")
        );
        assert_eq!(node.agent.as_str(), "codex");
        assert_eq!(workflows.get(&workflow_id).unwrap().nodes.len(), 1);
        assert!(raw.contains("model = \"gpt-5.6-sol\""));
        assert!(raw.contains("effort = \"xhigh\""));
        assert!(raw.contains("mode = \"read-only\""));
    }

    #[test]
    fn init_clobber_guard_and_force_and_unknown_agent() {
        let dir = std::env::temp_dir().join(format!("a2a-init-test-force-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let args = |extra: &[&str]| {
            let mut v = vec!["--dir".to_string(), dir.to_string_lossy().to_string()];
            v.extend(extra.iter().map(|s| s.to_string()));
            v
        };
        // First init succeeds.
        init_cmd(&args(&["--agents", "kiro"])).unwrap();
        // Second init REFUSES (would clobber the managed files).
        assert!(init_cmd(&args(&["--agents", "kiro"])).is_err());
        // ...but --force overwrites the managed set.
        init_cmd(&args(&["--agents", "kiro", "--force"])).unwrap();
        // An unknown agent name errors BEFORE writing anything.
        let bad = std::env::temp_dir().join(format!("a2a-init-test-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&bad);
        assert!(init_cmd(&[
            "--dir".to_string(),
            bad.to_string_lossy().to_string(),
            "--agents".to_string(),
            "kiro,bogus".to_string(),
        ])
        .is_err());
        assert!(
            !bad.join("a2a-bridge.toml").exists(),
            "no files written on bad --agents"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&bad);
    }

    #[test]
    fn reference_multi_agent_config_parses_and_loads() {
        // The committed examples/ config parses + its workflows load via ../prompts/.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/a2a-bridge.multi-agent.toml");
        let raw = std::fs::read_to_string(&path).unwrap();
        let cfg = config::RegistryConfig::parse(&raw).unwrap();
        let base = path.parent().unwrap();
        let wf = cfg.load_workflows(base).unwrap();
        assert_eq!(wf.len(), 4);
    }

    #[test]
    fn reference_containerized_config_parses_and_loads() {
        // The config `implement` uses — parses, snapshot-validates (kind-aware), and its workflows load.
        // Also pins the codex impl default (effort=high) so a bad edit to that agent fails loud here.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/a2a-bridge.containerized.toml");
        let raw = std::fs::read_to_string(&path).unwrap();
        let cfg = config::RegistryConfig::parse(&raw).unwrap();
        let base = path.parent().unwrap();
        let wf = cfg.load_workflows(base).unwrap();
        // The named workflows agents reach for are present (count is incidental).
        for id in ["design", "code-review", "implement-edit", "implement-fix"] {
            assert!(
                wf.keys().any(|k| k.as_str() == id),
                "workflow {id:?} missing"
            );
        }
        let snap = cfg.into_snapshot().unwrap();
        let impl_agent = snap
            .entries
            .iter()
            .find(|e| e.id.as_str() == "impl")
            .expect("impl agent present");
        assert_eq!(impl_agent.cmd.as_deref(), Some("codex-acp"));
        assert_eq!(impl_agent.effort, Some(bridge_core::domain::Effort::High));
        assert_eq!(impl_agent.kind, bridge_core::domain::AgentKind::ContainerRw);
    }

    #[test]
    fn manifest_parse_defaults_id_dedups_and_xor_input() {
        let base = std::path::Path::new(".");
        let items = super::parse_batch_manifest(
            r#"
[[item]]
input = "one"
"#,
            base,
        )
        .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].item_id, "0");
        assert_eq!(items[0].input, "one");

        assert!(super::parse_batch_manifest(
            r#"
[[item]]
id = "same"
input = "one"

[[item]]
id = "same"
input = "two"
"#,
            base,
        )
        .is_err());

        assert!(super::parse_batch_manifest(
            r#"
[[item]]
input = "one"
input_file = "one.md"
"#,
            base,
        )
        .is_err());

        assert!(super::parse_batch_manifest(
            r#"
[[item]]
id = "empty"
"#,
            base,
        )
        .is_err());

        assert!(super::parse_batch_manifest("", base).is_err());
    }

    #[test]
    fn task_spec_subcommand_is_registered() {
        let raw_args: Vec<String> = ["a2a-bridge", "task-spec", "schema"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            super::parse_top_subcommand(&raw_args),
            super::TopSubcommand::TaskSpec
        );

        assert!(super::task_spec_cmd(&["schema".to_string()]).is_ok());
        assert!(super::task_spec_cmd(&["template".to_string(), "implement".to_string()]).is_ok());

        let path = temp_task_spec_path("task-spec-registered");
        std::fs::write(&path, valid_implement_task_spec()).unwrap();
        assert!(
            super::task_spec_cmd(&["input".to_string(), path.to_string_lossy().to_string(),])
                .is_ok()
        );
        let _ = std::fs::remove_file(&path);

        assert!(super::task_spec_cmd(&["bogus".to_string()]).is_err());
    }

    #[test]
    fn validate_subcommand_is_registered_and_validates_reference_configs() {
        let raw_args: Vec<String> = ["a2a-bridge", "validate", "--config", "x"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            super::parse_top_subcommand(&raw_args),
            super::TopSubcommand::Validate
        );

        let root = super::repo_root();
        for rel in [
            "examples/a2a-bridge.multi-agent.toml",
            "examples/a2a-bridge.containerized.toml",
            "examples/a2a-bridge.containerized.podman.toml",
            "examples/a2a-bridge.workflows.toml",
            "examples/a2a-bridge.panel.toml",
        ] {
            let report = super::validate_config_file(
                &root.join(rel),
                super::ExamplesPolicy::Off,
                &[],
                super::ValidationScope::Full,
            )
            .unwrap();
            assert!(
                report.workflow_count > 0,
                "{rel} should load at least one workflow"
            );
        }
    }

    fn validate_repo_hygiene_args(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    fn validate_repo_hygiene_git(repo: &std::path::Path, args: &[&str]) {
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(args)
                .status()
                .unwrap()
                .success(),
            "git {args:?} should succeed"
        );
    }

    fn validate_repo_hygiene_temp_repo() -> (tempfile::TempDir, std::path::PathBuf) {
        let td = tempfile::tempdir().unwrap();
        let repo = td.path().to_path_buf();
        validate_repo_hygiene_git(&repo, &["init", "-q", "-b", "main"]);
        validate_repo_hygiene_git(&repo, &["config", "user.name", "t"]);
        validate_repo_hygiene_git(&repo, &["config", "user.email", "t@t"]);
        std::fs::write(repo.join("README.md"), "hi\n").unwrap();
        validate_repo_hygiene_git(&repo, &["add", "README.md"]);
        validate_repo_hygiene_git(&repo, &["commit", "-q", "-m", "init"]);
        (td, repo)
    }

    fn validate_repo_hygiene_write(repo: &std::path::Path, rel: &str, contents: &str) {
        let path = repo.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, contents).unwrap();
    }

    fn validate_repo_hygiene_write_allowlist(repo: &std::path::Path, entries: &[&str]) {
        let mut raw = entries.join("\n");
        if !raw.is_empty() {
            raw.push('\n');
        }
        validate_repo_hygiene_write(repo, DEFAULT_ARTIFACT_ALLOWLIST_PATH, &raw);
        validate_repo_hygiene_stage(repo, &[DEFAULT_ARTIFACT_ALLOWLIST_PATH]);
    }

    fn validate_repo_hygiene_stage(repo: &std::path::Path, rels: &[&str]) {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C").arg(repo).arg("add").args(rels);
        assert!(cmd.status().unwrap().success(), "git add {rels:?}");
    }

    fn validate_repo_hygiene_valid_config() -> &'static str {
        r#"
default = "codex"

[[agents]]
id = "codex"
cmd = "codex-acp"

[server]

[[workflows]]
id = "review"

[[workflows.nodes]]
id = "n"
agent = "codex"
prompt_file = "../prompts/project.md"
"#
    }

    fn validate_repo_hygiene_write_valid_artifacts(repo: &std::path::Path) {
        validate_repo_hygiene_write(
            repo,
            "examples/good.toml",
            validate_repo_hygiene_valid_config(),
        );
        validate_repo_hygiene_write(repo, "prompts/project.md", "review this\n");
        validate_repo_hygiene_stage(repo, &["examples/good.toml", "prompts/project.md"]);
        validate_repo_hygiene_write_allowlist(repo, &["examples/good.toml", "prompts/project.md"]);
    }

    #[test]
    fn validate_repo_hygiene_parse_validate_args_modes() {
        match super::parse_validate_args(&[]).unwrap() {
            super::ValidateMode::Config {
                config,
                examples_policy,
                project_markers,
            } => {
                assert_eq!(config, std::path::PathBuf::from(super::CONFIG_PATH));
                assert_eq!(examples_policy, super::ExamplesPolicy::Off);
                assert!(project_markers.is_empty());
            }
            other => panic!("expected config mode, got {other:?}"),
        }

        match super::parse_validate_args(&validate_repo_hygiene_args(&[
            "--repo-hygiene",
            "--artifact-allowlist",
            ".github/workflow-artifact-allowlist.txt",
        ]))
        .unwrap()
        {
            super::ValidateMode::RepoHygiene {
                allowlist_path: Some(path),
            } => assert_eq!(
                path,
                std::path::PathBuf::from(".github/workflow-artifact-allowlist.txt")
            ),
            other => panic!("expected repo hygiene mode, got {other:?}"),
        }

        for args in [
            &["--repo-hygiene", "--config", "x"][..],
            &["--repo-hygiene", "--examples-policy", "warn"][..],
            &["--repo-hygiene", "--project-marker", "x"][..],
            &[
                "--repo-hygiene",
                "--examples-policy",
                "warn",
                "--project-marker",
                "x",
            ][..],
            &["--artifact-allowlist", "x"][..],
        ] {
            let err = super::parse_validate_args(&validate_repo_hygiene_args(args))
                .unwrap_err()
                .to_string();
            assert!(err.contains(super::VALIDATE_USAGE));
        }

        match super::parse_validate_args(&validate_repo_hygiene_args(&[
            "--project-marker",
            "prism-mcp",
        ]))
        .unwrap()
        {
            super::ValidateMode::Config {
                examples_policy,
                project_markers,
                ..
            } => {
                assert_eq!(examples_policy, super::ExamplesPolicy::Warn);
                assert_eq!(project_markers, vec!["prism-mcp".to_string()]);
            }
            other => panic!("expected config mode, got {other:?}"),
        }

        assert!(super::VALIDATE_USAGE.contains("--repo-hygiene"));
        assert!(super::VALIDATE_USAGE.contains("/tmp (or /private/tmp on macOS)"));
    }

    #[test]
    fn validate_repo_hygiene_allowlist_parser_rejects_bad_content() {
        let parsed =
            super::parse_artifact_allowlist("examples/a.toml\r\nprompts/a.md\r\n").unwrap();
        assert_eq!(parsed.len(), 2);
        assert!(parsed.contains("examples/a.toml"));
        assert!(parsed.contains("prompts/a.md"));

        for (raw, expected) in [
            ("\n", "blank line"),
            ("examples/a.toml\nexamples/a.toml\n", "duplicate"),
            ("prompts/a.md\nexamples/a.toml\n", "not sorted"),
            ("/tmp/a.toml\n", "relative"),
            ("examples/nested/foo.toml\n", "outside root"),
            ("prompts/nested/foo.md\n", "outside root"),
            ("examples/foo.md\n", "outside root"),
            ("other/foo.toml\n", "outside root"),
            ("examples/résumé.toml\n", "ASCII"),
            ("\u{FEFF}examples/a.toml\n", "UTF-8 BOM"),
        ] {
            let err = super::parse_artifact_allowlist(raw)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(expected),
                "expected {expected:?} in error {err:?}"
            );
        }
    }

    #[test]
    fn validate_repo_hygiene_allowlist_comparison_and_report_format() {
        let tracked: BTreeSet<String> = ["examples/a.toml", "prompts/a.md"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let allowlist = tracked.clone();
        super::ensure_artifact_allowlist_matches(
            &tracked,
            &allowlist,
            DEFAULT_ARTIFACT_ALLOWLIST_PATH,
        )
        .unwrap();

        let stale: BTreeSet<String> = ["examples/missing.toml", "prompts/a.md"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let err =
            super::ensure_artifact_allowlist_matches(&tracked, &stale, "custom/allowlist.txt")
                .unwrap_err()
                .to_string();
        assert!(err.contains("examples/a.toml"));
        assert!(err.contains("examples/missing.toml"));
        assert!(err.contains("> 'custom/allowlist.txt'"));
        assert!(
            super::artifact_allowlist_regeneration_command("custom/my allowlist.txt")
                .contains("> 'custom/my allowlist.txt'")
        );

        let report = super::RepoHygieneReport {
            allowlist_path: std::path::PathBuf::from(".github/workflow-artifact-allowlist.txt"),
            allowlist_rel: ".github/workflow-artifact-allowlist.txt".to_string(),
            tracked_artifact_count: 2,
            validated_example_config_count: 1,
        };
        let output = super::format_repo_hygiene_report(&report);
        assert!(output.contains("allowlist: .github/workflow-artifact-allowlist.txt"));
        assert!(output.contains("tracked_artifacts: 2"));
        assert!(output.contains("validated_example_configs: 1"));
    }

    #[test]
    fn validate_repo_hygiene_git_backed_checks_cover_artifacts() {
        let (_td, repo) = validate_repo_hygiene_temp_repo();
        validate_repo_hygiene_write_valid_artifacts(&repo);
        let report = super::validate_repo_hygiene_at(&repo, None).unwrap();
        assert_eq!(report.tracked_artifact_count, 2);
        assert_eq!(report.validated_example_config_count, 1);

        let (_td, repo) = validate_repo_hygiene_temp_repo();
        validate_repo_hygiene_write_allowlist(&repo, &[]);
        validate_repo_hygiene_write(&repo, "examples/local.toml", "local\n");
        let err = super::validate_repo_hygiene_at(&repo, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("untracked root workflow artifacts"));
        assert!(err.contains("examples/local.toml"));

        let (_td, repo) = validate_repo_hygiene_temp_repo();
        validate_repo_hygiene_write_allowlist(&repo, &[]);
        validate_repo_hygiene_write(&repo, "prompts/local.md", "local\n");
        let err = super::validate_repo_hygiene_at(&repo, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("prompts/local.md"));

        let (_td, repo) = validate_repo_hygiene_temp_repo();
        validate_repo_hygiene_write_allowlist(&repo, &[]);
        validate_repo_hygiene_write(&repo, ".gitignore", "examples/*.toml\n");
        validate_repo_hygiene_stage(&repo, &[".gitignore"]);
        validate_repo_hygiene_write(&repo, "examples/ignored.toml", "ignored\n");
        let err = super::validate_repo_hygiene_at(&repo, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("examples/ignored.toml"));

        let (_td, repo) = validate_repo_hygiene_temp_repo();
        validate_repo_hygiene_write(repo.as_path(), DEFAULT_ARTIFACT_ALLOWLIST_PATH, "");
        let err = super::validate_repo_hygiene_at(&repo, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains(
            "artifact allowlist .github/workflow-artifact-allowlist.txt is not tracked by git"
        ));

        let (_td, repo) = validate_repo_hygiene_temp_repo();
        validate_repo_hygiene_write_valid_artifacts(&repo);
        validate_repo_hygiene_write(
            &repo,
            DEFAULT_ARTIFACT_ALLOWLIST_PATH,
            "examples/good.toml\nexamples/missing.toml\nprompts/project.md\n",
        );
        let err = super::validate_repo_hygiene_at(&repo, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unstaged changes"));
        assert!(err.contains(DEFAULT_ARTIFACT_ALLOWLIST_PATH));

        let (_td, repo) = validate_repo_hygiene_temp_repo();
        validate_repo_hygiene_write_valid_artifacts(&repo);
        validate_repo_hygiene_write(&repo, "examples/good.toml", "not toml");
        let err = super::validate_repo_hygiene_at(&repo, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unstaged changes"));
        assert!(err.contains("examples/good.toml"));

        let (_td, repo) = validate_repo_hygiene_temp_repo();
        let external = repo
            .parent()
            .unwrap()
            .join("external-workflow-artifact-allowlist.txt");
        std::fs::write(&external, "").unwrap();
        let err = super::validate_repo_hygiene_at(&repo, Some(&external))
            .unwrap_err()
            .to_string();
        assert!(err.contains("must live under repository root"));

        #[cfg(unix)]
        {
            let (_td, repo) = validate_repo_hygiene_temp_repo();
            validate_repo_hygiene_write_valid_artifacts(&repo);
            let external = repo.parent().unwrap().join("external-allowlist.txt");
            std::fs::write(&external, "examples/good.toml\nprompts/project.md\n").unwrap();
            let symlink_rel = ".github/symlink-allowlist.txt";
            std::os::unix::fs::symlink(&external, repo.join(symlink_rel)).unwrap();
            validate_repo_hygiene_stage(&repo, &[symlink_rel]);
            let err =
                super::validate_repo_hygiene_at(&repo, Some(std::path::Path::new(symlink_rel)))
                    .unwrap_err()
                    .to_string();
            assert!(err.contains("resolves outside repository root"));
        }

        let (_td, repo) = validate_repo_hygiene_temp_repo();
        validate_repo_hygiene_write_valid_artifacts(&repo);
        validate_repo_hygiene_write_allowlist(&repo, &["prompts/project.md"]);
        let err = super::validate_repo_hygiene_at(&repo, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("tracked artifacts missing from allowlist"));
        assert!(err.contains("examples/good.toml"));

        let (_td, repo) = validate_repo_hygiene_temp_repo();
        validate_repo_hygiene_write_valid_artifacts(&repo);
        validate_repo_hygiene_write_allowlist(
            &repo,
            &[
                "examples/good.toml",
                "examples/missing.toml",
                "prompts/project.md",
            ],
        );
        let err = super::validate_repo_hygiene_at(&repo, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("allowlist entries without tracked files"));
        assert!(err.contains("examples/missing.toml"));

        let (_td, repo) = validate_repo_hygiene_temp_repo();
        validate_repo_hygiene_write_allowlist(&repo, &[]);
        validate_repo_hygiene_write(&repo, "examples/sample-input.md", "sample\n");
        super::validate_repo_hygiene_at(&repo, None).unwrap();

        let (_td, repo) = validate_repo_hygiene_temp_repo();
        let err = super::validate_repo_hygiene_at(&repo, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("artifact allowlist not found"));
        assert!(err.contains("repository root"));

        let (_td, repo) = validate_repo_hygiene_temp_repo();
        validate_repo_hygiene_write(&repo, "examples/bad.toml", "not toml");
        validate_repo_hygiene_stage(&repo, &["examples/bad.toml"]);
        validate_repo_hygiene_write_allowlist(&repo, &["examples/bad.toml"]);
        let err = super::validate_repo_hygiene_at(&repo, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("tracked example configs failed validation"));
        assert!(err.contains("examples/bad.toml"));
    }

    #[test]
    fn validate_rejects_invalid_startup_only_sections() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("a2a-bridge.toml");
        let base = "default=\"codex\"\n[[agents]]\nid=\"codex\"\ncmd=\"codex-acp\"\n[server]\n";

        std::fs::write(
            &cfg,
            format!("{base}\n[batch]\nmax_concurrent = 0\n").as_bytes(),
        )
        .unwrap();
        let err = super::validate_config_file(
            &cfg,
            super::ExamplesPolicy::Off,
            &[],
            super::ValidationScope::Startup,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("[batch] max_concurrent"),
            "batch validation should match serve/mcp startup"
        );

        std::fs::write(
            &cfg,
            format!("{base}\n[worktrees]\nenabled = true\n").as_bytes(),
        )
        .unwrap();
        let err = super::validate_config_file(
            &cfg,
            super::ExamplesPolicy::Off,
            &[],
            super::ValidationScope::Startup,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("[worktrees] enabled requires allowed_cwd_root"),
            "worktree validation should match serve/mcp startup"
        );
    }

    #[test]
    fn startup_validation_skips_language_profile_details() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("a2a-bridge.toml");
        std::fs::write(
            &cfg,
            r#"
default = "codex"

[[agents]]
id = "codex"
cmd = "codex-acp"

[server]

[[languages]]
id = "rust"
fetch = "cargo fetch --locked"
warm_cache = "a2a-test-cache"
dep_cache_path = "/cargo"
verify_cache_path = "/verify"
"#,
        )
        .unwrap();

        super::validate_config_file(
            &cfg,
            super::ExamplesPolicy::Off,
            &[],
            super::ValidationScope::Startup,
        )
        .unwrap();
        let err = super::validate_config_file(
            &cfg,
            super::ExamplesPolicy::Off,
            &[],
            super::ValidationScope::Full,
        )
        .unwrap_err();
        assert!(err.to_string().contains("language profiles"));
    }

    #[test]
    fn startup_validation_still_catches_a_warm_cache_verify_cache_alias() {
        // F-1 item 3 review fix: the alias rejection moved from `language_profiles` (only reached under
        // `ValidationScope::Full`, e.g. `a2a-bridge validate --config`) into `RegistryConfig::parse`
        // itself — so `serve`/`mcp`'s OWN boot preflight (`ValidationScope::Startup`, which the PRECEDING
        // test proves skips `language_profiles`'s OTHER checks) still refuses an aliased config, instead
        // of booting a server that will silently corrupt a shared cache volume the first time `implement`
        // runs against it.
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("a2a-bridge.toml");
        std::fs::write(
            &cfg,
            r#"
default = "codex"

[[agents]]
id = "codex"
cmd = "codex-acp"

[server]

[verify]
image = "i"
cache = "shared-cache"
egress = "open"

[[languages]]
id = "rust"
fetch = "cargo fetch --locked"
warm_cache = "shared-cache"
dep_cache_path = "/cargo"
verify_cache_path = "/verify"
[[languages.verify]]
name = "t"
cmd = "cargo test"
"#,
        )
        .unwrap();

        // ValidationScope::Startup is EXACTLY what serve_cmd/mcp_cmd run at their own boot, before ever
        // reaching FileConfigSource::load — this is the operator-visible surface the review asked for.
        let err = super::validate_config_file(
            &cfg,
            super::ExamplesPolicy::Off,
            &[],
            super::ValidationScope::Startup,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("warm_cache"), "{msg}");
        assert!(msg.contains("[verify].cache"), "{msg}");

        // `validate --config` (ValidationScope::Full, config.rs's own suite already covers the direct
        // RegistryConfig::parse case) surfaces the identical rejection.
        let err = super::validate_config_file(
            &cfg,
            super::ExamplesPolicy::Off,
            &[],
            super::ValidationScope::Full,
        )
        .unwrap_err();
        assert!(err.to_string().contains("warm_cache"), "{err}");
    }

    #[test]
    fn examples_policy_flags_project_specific_examples() {
        let dir = tempfile::tempdir().unwrap();
        let examples = dir.path().join("examples");
        std::fs::create_dir(&examples).unwrap();
        let cfg = examples.join("project.toml");
        std::fs::write(
            &cfg,
            "command = \"/Users/wesleyjinks/code/slicing/target/release/prism-mcp\"",
        )
        .unwrap();
        let matched = super::has_project_marker_in_examples(
            &cfg,
            "command = \"/Users/wesleyjinks/code/slicing/target/release/prism-mcp\"",
            &["code/slicing".to_string()],
        );
        assert!(
            matched,
            "examples policy should flag project-specific material in examples/"
        );
    }

    #[test]
    fn examples_policy_uses_runtime_examples_path() {
        let dir = tempfile::tempdir().unwrap();
        let examples = dir.path().join("examples");
        std::fs::create_dir(&examples).unwrap();
        let cfg = examples.join("project.toml");
        std::fs::write(&cfg, "command = \"prism-mcp\"\n").unwrap();
        assert!(super::has_project_marker_in_examples(
            &cfg,
            "command = \"prism-mcp\"\n",
            &["prism-mcp".to_string()],
        ));
        let warnings =
            super::examples_policy_warning_for_config(&std::fs::canonicalize(&cfg).unwrap());
        assert!(
            warnings
                .first()
                .is_some_and(|w| w.contains(&examples.to_string_lossy().to_string())),
            "policy warning should derive the examples root from the runtime config path"
        );
    }

    #[test]
    fn examples_policy_rejects_empty_markers() {
        assert!(super::finalize_examples_policy(
            Some(super::ExamplesPolicy::Deny),
            &["".to_string()]
        )
        .is_err());
        assert!(super::finalize_examples_policy(
            Some(super::ExamplesPolicy::Warn),
            &["   ".to_string()]
        )
        .is_err());
    }

    #[test]
    fn examples_policy_explicit_off_does_not_promote_markers() {
        assert_eq!(
            super::finalize_examples_policy(None, &["prism-mcp".to_string()]).unwrap(),
            super::ExamplesPolicy::Warn
        );
        assert_eq!(
            super::finalize_examples_policy(
                Some(super::ExamplesPolicy::Off),
                &["prism-mcp".to_string()]
            )
            .unwrap(),
            super::ExamplesPolicy::Off
        );
    }

    #[test]
    fn examples_policy_scans_resolved_workflow_prompt_files() {
        let dir = tempfile::tempdir().unwrap();
        let examples = dir.path().join("examples");
        let prompts = dir.path().join("prompts");
        std::fs::create_dir(&examples).unwrap();
        std::fs::create_dir(&prompts).unwrap();
        std::fs::write(prompts.join("project.md"), "use prism-mcp here\n").unwrap();
        let cfg = examples.join("project.toml");
        std::fs::write(
            &cfg,
            r#"
default = "codex"

[[agents]]
id = "codex"
cmd = "codex-acp"

[server]

[[workflows]]
id = "review"

[[workflows.nodes]]
id = "n"
agent = "codex"
prompt_file = "../prompts/project.md"
"#,
        )
        .unwrap();

        let err = super::validate_config_file(
            &cfg,
            super::ExamplesPolicy::Deny,
            &["prism-mcp".to_string()],
            super::ValidationScope::Full,
        )
        .unwrap_err();
        assert!(err.to_string().contains("examples policy denied"));
    }

    #[test]
    fn examples_policy_scans_named_prompt_files_even_when_unused() {
        let dir = tempfile::tempdir().unwrap();
        let examples = dir.path().join("examples");
        let prompts = dir.path().join("prompts");
        std::fs::create_dir(&examples).unwrap();
        std::fs::create_dir(&prompts).unwrap();
        std::fs::write(prompts.join("named.md"), "marker: prism-mcp\n").unwrap();
        let cfg = examples.join("project.toml");
        std::fs::write(
            &cfg,
            r#"
default = "codex"

[[agents]]
id = "codex"
cmd = "codex-acp"

[server]

[[prompts]]
id = "project"
file = "../prompts/named.md"
"#,
        )
        .unwrap();

        let err = super::validate_config_file(
            &cfg,
            super::ExamplesPolicy::Deny,
            &["prism-mcp".to_string()],
            super::ValidationScope::Full,
        )
        .unwrap_err();
        assert!(err.to_string().contains("examples policy denied"));
    }

    #[test]
    fn brief_lint_warn_only_allows_violation_and_strict_rejects() {
        let report = bridge_core::brief_lint::lint_brief(
            "The root cause is settled. Treat this as given.",
            bridge_core::brief_lint::BriefLintKind::RunWorkflow,
        );
        assert!(report.has_violations());
        assert!(super::enforce_strict_brief_lint("run-workflow", &report, false).is_ok());
        let err = super::enforce_strict_brief_lint("run-workflow", &report, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("--strict-brief rejected"));
    }

    #[test]
    fn run_workflow_harvest_audit_store_uses_git_artifact_without_configured_store() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let cfg =
            RegistryConfig::parse("default=\"k\"\n[[agents]]\nid=\"k\"\ncmd=\"k\"\n[server]\n")
                .unwrap();
        let (store, path) = super::run_workflow_harvest_audit_store(
            &cfg,
            None,
            dir.path(),
            dir.path(),
            "run-1",
            true,
        )
        .unwrap();

        let path = path.expect("enabled harvest should expose an audit store path");
        assert!(store.retains_audit_records());
        assert_eq!(
            path,
            dir.path()
                .join(".git")
                .join("a2a-bridge")
                .join("run-workflow")
                .join("run-1")
                .join("harvest-audit.sqlite")
        );
        assert!(path.exists(), "SQLite audit store should be materialized");
    }

    #[test]
    fn run_workflow_harvest_audit_store_does_not_create_configured_parent() {
        let dir = tempfile::tempdir().unwrap();
        let configured = dir
            .path()
            .join("configured")
            .join("missing-parent")
            .join("harvest.sqlite");
        let cfg = RegistryConfig::parse(&format!(
            "default=\"k\"\n[[agents]]\nid=\"k\"\ncmd=\"k\"\n[server]\n[store]\npath={configured:?}\n"
        ))
        .unwrap();

        let error = super::run_workflow_harvest_audit_store(
            &cfg,
            None,
            dir.path(),
            dir.path(),
            "run-1",
            true,
        )
        .err()
        .expect("an unavailable configured store must refuse harvest setup");

        assert!(error.to_string().contains("was not admitted"), "{error}");
        assert!(
            !configured.parent().unwrap().exists(),
            "the configured store parent must remain absent"
        );
    }

    #[test]
    fn run_workflow_harvest_audit_store_does_not_reopen_rejected_configured_store() {
        fn user_schema(path: &std::path::Path) -> Vec<(String, String, String)> {
            let connection = rusqlite::Connection::open(path).unwrap();
            let mut statement = connection
                .prepare(
                    "SELECT type, name, COALESCE(sql, '')
                     FROM sqlite_schema
                     WHERE name NOT GLOB 'sqlite_*'
                     ORDER BY type COLLATE BINARY, name COLLATE BINARY",
                )
                .unwrap();
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        }

        let dir = tempfile::tempdir().unwrap();
        let configured = dir.path().join("malformed-configured.sqlite");
        drop(SqliteStore::open(&configured).unwrap());
        let connection = rusqlite::Connection::open(&configured).unwrap();
        connection
            .execute_batch(
                "DROP TABLE task_attempt_locators;
                 DROP TABLE attempt_identities;
                 DROP TABLE workflow_attempt_summaries;
                 DROP TABLE workflow_history_attachment;
                 DROP TABLE workflow_history_rewrite_reserve;
                 ALTER TABLE sessions DROP COLUMN session_id;",
            )
            .unwrap();
        drop(connection);
        let typed_error = SqliteStore::open_configured_history_read_only(&configured)
            .err()
            .expect("the malformed configured store must fail typed admission");
        assert_eq!(
            typed_error.reason,
            bridge_core::workflow_history::LedgerUnavailableReason::Corruption
        );
        let before = user_schema(&configured);
        let cfg = RegistryConfig::parse(&format!(
            "default=\"k\"\n[[agents]]\nid=\"k\"\ncmd=\"k\"\n[server]\n[store]\npath={configured:?}\n"
        ))
        .unwrap();

        let outcome = super::run_workflow_harvest_audit_store(
            &cfg,
            None,
            dir.path(),
            dir.path(),
            "run-1",
            true,
        );

        assert!(
            outcome.is_err(),
            "harvest setup must not reopen a configured path after typed admission failed"
        );
        assert_eq!(
            user_schema(&configured),
            before,
            "harvest setup mutated the rejected configured store"
        );
    }

    #[test]
    fn run_workflow_harvest_audit_store_reuses_admitted_configured_store() {
        let dir = tempfile::tempdir().unwrap();
        let configured = dir.path().join("configured.sqlite");
        let admitted = Arc::new(SqliteStore::open_shared_history(&configured).unwrap());
        let cfg = RegistryConfig::parse(&format!(
            "default=\"k\"\n[[agents]]\nid=\"k\"\ncmd=\"k\"\n[server]\n[store]\npath={configured:?}\n"
        ))
        .unwrap();

        let (store, path) = super::run_workflow_harvest_audit_store(
            &cfg,
            Some(admitted),
            dir.path(),
            dir.path(),
            "run-1",
            true,
        )
        .unwrap();

        assert!(store.retains_audit_records());
        assert_eq!(path.as_deref(), Some(configured.as_path()));
    }

    #[test]
    fn brief_lint_writes_run_workflow_sidecar_artifact() {
        let out = temp_task_spec_path("brief-lint-run-workflow-out.md");
        let _ = std::fs::remove_file(&out);
        let artifact = super::run_workflow_brief_lint_artifact_path(&out);
        let _ = std::fs::remove_file(&artifact);
        let report = bridge_core::brief_lint::lint_brief(
            "Choose one:
A) Stop.
B) Continue.",
            bridge_core::brief_lint::BriefLintKind::RunWorkflow,
        );
        super::write_run_workflow_brief_lint_artifact(Some(&out), None, None, &report, false);
        let json = std::fs::read_to_string(&artifact).unwrap();
        assert!(json.contains("option-menu"));
        let _ = std::fs::remove_file(&artifact);
    }

    #[test]
    fn brief_lint_writes_run_workflow_git_artifact_and_sidecar_with_out() {
        let root = temp_task_spec_path("brief-lint-run-workflow-out-root");
        let out = temp_task_spec_path("brief-lint-run-workflow-out.md");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_file(&out);
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let run_artifact =
            super::run_workflow_brief_lint_run_artifact_path(&root, "run-1").unwrap();
        let sidecar = super::run_workflow_brief_lint_artifact_path(&out);
        let _ = std::fs::remove_file(&sidecar);
        let report = bridge_core::brief_lint::lint_brief(
            "Choose one:
A) Stop.
B) Continue.",
            bridge_core::brief_lint::BriefLintKind::RunWorkflow,
        );
        super::write_run_workflow_brief_lint_artifact(
            Some(&out),
            Some(&root),
            Some("run-1"),
            &report,
            false,
        );
        let run_json = std::fs::read_to_string(&run_artifact).unwrap();
        let sidecar_json = std::fs::read_to_string(&sidecar).unwrap();
        assert!(run_json.contains("option-menu"));
        assert!(sidecar_json.contains("option-menu"));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_file(&sidecar);
    }

    #[test]
    fn brief_lint_writes_run_workflow_git_artifact_without_out() {
        let root = temp_task_spec_path("brief-lint-run-workflow-root");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let artifact = super::run_workflow_brief_lint_run_artifact_path(&root, "run-1").unwrap();
        let report = bridge_core::brief_lint::lint_brief(
            "Choose one:\nA) Stop.\nB) Continue.",
            bridge_core::brief_lint::BriefLintKind::RunWorkflow,
        );
        super::write_run_workflow_brief_lint_artifact(
            None,
            Some(&root),
            Some("run-1"),
            &report,
            false,
        );
        let json = std::fs::read_to_string(&artifact).unwrap();
        assert!(json.contains("option-menu"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn brief_lint_writes_clean_run_workflow_git_artifact_without_out() {
        let root = temp_task_spec_path("brief-lint-run-workflow-clean-root");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let artifact = super::run_workflow_brief_lint_run_artifact_path(&root, "clean").unwrap();
        let report = bridge_core::brief_lint::lint_brief(
            "Review the implementation and report any findings.",
            bridge_core::brief_lint::BriefLintKind::RunWorkflow,
        );
        assert!(report.is_empty());
        super::write_run_workflow_brief_lint_artifact(
            None,
            Some(&root),
            Some("clean"),
            &report,
            false,
        );
        let json = std::fs::read_to_string(&artifact).unwrap();
        assert!(json.contains("\"findings\": []"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn brief_lint_writes_implement_clone_artifact() {
        let clone = temp_task_spec_path("brief-lint-implement-clone");
        let _ = std::fs::remove_dir_all(&clone);
        std::fs::create_dir_all(clone.join(".git")).unwrap();
        let report = bridge_core::brief_lint::lint_brief(
            "The root cause is settled.",
            bridge_core::brief_lint::BriefLintKind::Implement,
        );
        super::write_implement_brief_lint_artifact(&clone, &report, false);
        let json = std::fs::read_to_string(clone.join(".git/a2a-bridge/brief-lint.json")).unwrap();
        assert!(json.contains("premise-without-license"));
        let _ = std::fs::remove_dir_all(&clone);
    }

    #[test]
    fn read_input_file() {
        let path = temp_task_spec_path("read-input-file");
        std::fs::write(&path, "raw file contents\n").unwrap();
        let raw = super::read_input(&path.to_string_lossy()).unwrap();
        assert_eq!(raw, "raw file contents\n");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn task_spec_template_round_trips() {
        let t = bridge_core::task_spec::template("implement").unwrap();
        assert!(bridge_core::task_spec::parse(&t).is_ok());
        assert!(bridge_core::task_spec::task_types().contains(&"implement"));
    }

    // ===== E8a — prompt CLI (T7..T9) =====

    #[test]
    fn prompt_list_sorts_ids_no_file_io() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("a2a-bridge.toml");
        // `file` points at a MISSING file — `list` must still work (no read).
        std::fs::write(
            &cfg,
            "default=\"codex\"\n[[agents]]\nid=\"codex\"\ncmd=\"codex-acp\"\n\
            [[prompts]]\nid=\"zeta\"\nfile=\"missing.md\"\ndescription=\"z\"\n\
            [[prompts]]\nid=\"alpha\"\ntext=\"hi\"\n[server]\naddr=\"127.0.0.1:8080\"\n",
        )
        .unwrap();
        let out = super::prompt_list_lines(&cfg).unwrap();
        assert_eq!(
            out,
            vec![
                "alpha — (no description)".to_string(),
                "zeta — z".to_string()
            ]
        );
    }

    #[test]
    fn prompt_show_resolves_one_and_errors_on_unknown() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("r.md"), "REVIEW {{input}}\n").unwrap();
        let cfg = dir.path().join("a2a-bridge.toml");
        std::fs::write(
            &cfg,
            "default=\"codex\"\n[[agents]]\nid=\"codex\"\ncmd=\"codex-acp\"\n\
            [[prompts]]\nid=\"rev\"\nfile=\"r.md\"\n[[prompts]]\nid=\"s\"\ntext=\"hi\"\n\
            [server]\naddr=\"127.0.0.1:8080\"\n",
        )
        .unwrap();
        assert_eq!(
            super::prompt_show_text(&cfg, "rev").unwrap(),
            "REVIEW {{input}}\n"
        );
        assert_eq!(super::prompt_show_text(&cfg, "s").unwrap(), "hi");
        let err = super::prompt_show_text(&cfg, "ghost")
            .unwrap_err()
            .to_string();
        assert!(err.contains("ghost") && err.contains("rev")); // unknown + available ids
    }

    #[test]
    fn prompt_cmd_dispatch_help_unknown_sub_and_strict_args() {
        let s = |a: &str| a.to_string();
        assert!(super::prompt_cmd(&[s("--help")]).is_ok());
        assert!(super::prompt_cmd(&[s("bogus")]).is_err());
        assert!(super::prompt_cmd(&[]).is_err()); // missing subcommand
        assert!(super::prompt_cmd(&[s("show"), s("x"), s("--resolved")]).is_err());
        assert!(super::prompt_cmd(&[s("list"), s("--bogusflag")]).is_err());
        assert!(super::prompt_cmd(&[s("list"), s("extra")]).is_err());
        assert!(super::prompt_cmd(&[s("show"), s("a"), s("b")]).is_err());
    }

    fn temp_task_spec_path(label: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("a2a-{label}-{}-{nanos}.md", std::process::id()))
    }

    fn valid_implement_task_spec() -> &'static str {
        "\
---
task-type: implement
---
# Add task-spec CLI

## Description
Add the task-spec command.

## Acceptance Criteria
The command prints schemas, templates, and validates input.
"
    }

    // ---- Task 10: task watch <id> arg-parsing ----

    /// `task watch <id>` with no optional flags: id parsed, url defaults, from is None.
    #[test]
    fn task_watch_parses_id_only() {
        // Simulate the args slice that task_cmd receives: ["watch", "<id>"]
        let args = vec!["watch".to_string(), "task-abc-123".to_string()];
        let sub = args.first().map(|s| s.as_str()).unwrap();
        assert_eq!(sub, "watch");

        let id = args.get(1).cloned().expect("id present");
        assert_eq!(id, "task-abc-123");

        let url = flag(&args, "--url").unwrap_or("http://127.0.0.1:8080");
        assert_eq!(url, "http://127.0.0.1:8080");

        let from: Option<i64> = flag(&args, "--from").and_then(|s| s.parse().ok());
        assert!(from.is_none());
    }

    /// `task watch <id> --url <url>` overrides the default url.
    #[test]
    fn task_watch_parses_url_override() {
        let args = vec![
            "watch".to_string(),
            "task-abc-123".to_string(),
            "--url".to_string(),
            "http://10.0.0.1:9090".to_string(),
        ];
        let id = args.get(1).cloned().expect("id present");
        assert_eq!(id, "task-abc-123");

        let url = flag(&args, "--url").unwrap_or("http://127.0.0.1:8080");
        assert_eq!(url, "http://10.0.0.1:9090");
    }

    /// `task watch <id> --from <seq>` parses the cursor as i64.
    #[test]
    fn task_watch_parses_from_cursor() {
        let args = vec![
            "watch".to_string(),
            "task-abc-123".to_string(),
            "--from".to_string(),
            "42".to_string(),
        ];
        let from: Option<i64> = flag(&args, "--from").and_then(|s| s.parse().ok());
        assert_eq!(from, Some(42));
    }

    /// `task watch <id> --url <u> --from <seq>` — all three fields parse together.
    #[test]
    fn task_watch_parses_all_fields() {
        let args = vec![
            "watch".to_string(),
            "task-xyz".to_string(),
            "--url".to_string(),
            "http://bridge:8080".to_string(),
            "--from".to_string(),
            "7".to_string(),
        ];
        let id = args.get(1).cloned().expect("id");
        let url = flag(&args, "--url").unwrap_or("http://127.0.0.1:8080");
        let from: Option<i64> = flag(&args, "--from").and_then(|s| s.parse().ok());

        assert_eq!(id, "task-xyz");
        assert_eq!(url, "http://bridge:8080");
        assert_eq!(from, Some(7));
    }

    /// Missing `<id>` after `watch` returns an error (mirrors `task get` behaviour).
    #[test]
    fn task_watch_missing_id_is_error() {
        let args = ["watch".to_string()];
        let result = args.get(1).cloned().ok_or("task watch: missing <id>");
        assert!(result.is_err());
    }

    // ── Activity liveness I3: the client heartbeat ───────────────────────────

    /// I3: `submit` asks for a watched turn exactly while its heartbeat is on, and the
    /// heartbeat flags never become the route.
    #[test]
    fn submit_sends_client_watching_only_while_the_heartbeat_is_on() {
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let raw: Vec<String> = ["--heartbeat-secs", "30", "review", "--input", "brief.md"]
            .iter()
            .map(|arg| arg.to_string())
            .collect();
        let args = heartbeat::strip_heartbeat_flags(&raw);

        let on = super::submit_message(&args, &identity, "go".into(), true);
        assert_eq!(on["metadata"]["a2a-bridge.client_watching"], "true");
        assert_eq!(on["metadata"]["a2a-bridge.skill"], "review");
        assert_eq!(on["taskId"], identity.execution_id.as_str());

        let off = super::submit_message(&args, &identity, "go".into(), false);
        assert!(off["metadata"].get("a2a-bridge.client_watching").is_none());
        assert_eq!(
            heartbeat::heartbeat_interval(&raw, None),
            Ok(Some(Duration::from_secs(30)))
        );
    }

    #[test]
    fn worktrees_mask_the_fork_capability_from_the_catalog() {
        let caps = |fork| bridge_core::catalog::AgentCaps {
            fork,
            ..Default::default()
        };
        let mut catalog = bridge_core::catalog::ModelCatalog::from([
            ("a".to_owned(), caps(true)),
            ("b".to_owned(), caps(false)),
        ]);
        super::mask_fork_for_worktrees(&mut catalog, false);
        assert!(catalog["a"].fork);
        super::mask_fork_for_worktrees(&mut catalog, true);
        assert!(catalog.values().all(|c| !c.fork));
    }

    #[test]
    fn issue267_cli_handoff_and_preview() {
        let args = "--input brief --context dest --agent target --handoff-from old"
            .split_whitespace()
            .map(String::from)
            .collect::<Vec<_>>();
        super::validate_handoff_args(&args).unwrap();
        assert!(super::validate_handoff_args(&args[..7]).is_err());
        assert!(super::validate_handoff_args(&args[4..]).is_err());
        let msg = super::submit_message(
            &args,
            &bridge_core::ids::AttemptIdentity::initial().unwrap(),
            "continue".into(),
            false,
        );
        assert_eq!(msg["metadata"]["a2a-bridge.handoff_from"], "old");
        assert!(msg["metadata"].get("a2a-bridge.skill").is_none());
        assert_eq!(
            super::build_session_rpc(&["handoff-preview".into(), "old".into()]).unwrap(),
            (
                "SessionHandoffPreview",
                serde_json::json!({"contextId":"old"})
            )
        );
        assert_eq!(
            super::build_session_rpc(&["list".into()]).unwrap(),
            ("SessionList", serde_json::json!({}))
        );
    }

    /// `submit --fork-from` sets the bridge-private fork key, names the new context with
    /// `--context`, and is documented in the help text; its value is never taken for the skill.
    #[test]
    fn submit_fork_from_sets_the_fork_key_and_is_documented() {
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let args: Vec<String> = [
            "--input",
            "brief.md",
            "--fork-from",
            "src",
            "--context",
            "child",
        ]
        .iter()
        .map(|arg| arg.to_string())
        .collect();
        let message = super::submit_message(&args, &identity, "go".into(), false);
        assert_eq!(message["metadata"]["a2a-bridge.fork_from"], "src");
        assert_eq!(message["contextId"], "child");
        assert!(
            message["metadata"].get("a2a-bridge.skill").is_none(),
            "{message:?}"
        );

        let plain: Vec<String> = ["--input", "brief.md"]
            .iter()
            .map(|a| a.to_string())
            .collect();
        let message = super::submit_message(&plain, &identity, "go".into(), false);
        assert!(message["metadata"].get("a2a-bridge.fork_from").is_none());

        assert!(super::SUBMIT_USAGE.contains("--fork-from <id>"));
        assert!(super::SUBMIT_USAGE.contains("a2a-bridge.fork_from"));
    }

    /// Only a `--fork-from` submit prints the new context id; a plain submit's output is unchanged
    /// even when the server's reply carries a context id.
    #[test]
    fn submit_prints_the_context_id_only_for_a_fork() {
        let args = |list: &[&str]| list.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        let reply = serde_json::json!({"result": {"task": {"id": "t", "contextId": "c"}}});
        let fork = args(&["--input", "brief.md", "--fork-from", "src"]);
        let plain = args(&["--input", "brief.md"]);
        assert_eq!(super::forked_context_id(&fork, &reply), Some("c"));
        assert_eq!(super::forked_context_id(&plain, &reply), None);
        let no_context = serde_json::json!({"result": {"task": {"id": "t"}}});
        assert_eq!(super::forked_context_id(&fork, &no_context), None);
    }

    /// I3: `run-workflow` takes the heartbeat flags without its own parser refusing them.
    #[test]
    fn run_workflow_accepts_the_heartbeat_flags() {
        let raw: Vec<String> = ["wf", "--input", "in.md", "--no-heartbeat"]
            .iter()
            .map(|arg| arg.to_string())
            .collect();
        assert!(super::parse_run_workflow_args(&raw).is_err());
        let (workflow_id, ..) =
            super::parse_run_workflow_args(&heartbeat::strip_heartbeat_flags(&raw)).unwrap();
        assert_eq!(workflow_id, "wf");
        assert_eq!(heartbeat::heartbeat_interval(&raw, None), Ok(None));
    }

    /// Stands in for the ACP backend at the board seam: a node turn registers on the board
    /// under the key its `TurnMeta` names, with one open tool, and runs 90 virtual seconds.
    struct BoardRegisteringBackend {
        board: Arc<bridge_core::turn_liveness::TurnLivenessBoard>,
        staged: std::sync::Mutex<Option<bridge_core::turn_liveness::TurnLivenessRequestV1>>,
    }

    struct NodeTurnProbe(bridge_core::turn_liveness::TurnLivenessTracker);

    impl bridge_core::turn_liveness::TurnLivenessProbeV1 for NodeTurnProbe {
        fn snapshot(&self) -> bridge_core::turn_liveness::TurnLivenessSnapshotV1 {
            self.0.snapshot(60_000, "codex")
        }
    }

    #[async_trait::async_trait]
    impl bridge_core::ports::AgentBackend for BoardRegisteringBackend {
        async fn prompt(
            &self,
            _session: &bridge_core::ids::SessionId,
            _parts: Vec<bridge_core::domain::Part>,
        ) -> Result<bridge_core::ports::BackendStream, BridgeError> {
            use bridge_core::turn_liveness::{
                resolve_turn_liveness_v1, ToolCallPhaseV1, ToolObservationV1, TurnActivityV1,
                TurnLivenessTracker,
            };
            let request = self.staged.lock().unwrap().take().unwrap_or_default();
            let mut tracker = TurnLivenessTracker::new(resolve_turn_liveness_v1(&request, None));
            tracker.observe(
                5_000,
                TurnActivityV1::Tool(ToolObservationV1 {
                    raw_id: "call-1",
                    status: Some(ToolCallPhaseV1::InProgress),
                    title: Some("cargo test"),
                    kind: Some("execute"),
                }),
            );
            let registration = request.observer_key.map(|key| {
                self.board
                    .register(key, "turn-node", Arc::new(NodeTurnProbe(tracker)))
            });
            let turn = futures::stream::once(async move {
                let _registration = registration;
                tokio::time::sleep(Duration::from_secs(90)).await;
            });
            Ok(Box::pin(futures::StreamExt::flat_map(turn, |()| {
                futures::stream::iter(vec![
                    Ok(bridge_core::ports::Update::Text("OK".into())),
                    Ok(bridge_core::ports::Update::Done {
                        stop_reason: "end_turn".into(),
                        prefix_attestation: Default::default(),
                    }),
                ])
            })))
        }

        async fn cancel(&self, _session: &bridge_core::ids::SessionId) -> Result<(), BridgeError> {
            Ok(())
        }

        async fn configure_turn(
            &self,
            _session: &bridge_core::ids::SessionId,
            meta: bridge_core::permission::TurnMeta,
        ) {
            *self.staged.lock().unwrap() = Some(meta.liveness);
        }
    }

    struct BoardRegisteringRegistry {
        backend: Arc<BoardRegisteringBackend>,
    }

    #[async_trait::async_trait]
    impl bridge_core::ports::AgentRegistry for BoardRegisteringRegistry {
        async fn resolve(
            &self,
            _id: &bridge_core::ids::AgentId,
        ) -> Result<bridge_core::ports::Resolved, BridgeError> {
            Ok(bridge_core::ports::Resolved {
                entry: Arc::new(acp_entry("codex")),
                backend: self.backend.clone(),
                lease: Box::new(ReviewTelemetryLease),
            })
        }

        fn default_id(&self) -> bridge_core::ids::AgentId {
            bridge_core::ids::AgentId::parse("codex").unwrap()
        }

        async fn apply(
            &self,
            _snapshot: bridge_core::domain::RegistrySnapshot,
        ) -> Result<(), BridgeError> {
            Ok(())
        }

        fn list(&self) -> Vec<bridge_core::ids::AgentId> {
            vec![self.default_id()]
        }
    }

    #[derive(Clone, Default)]
    struct CapturedStderr(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedStderr {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// I3: a local workflow, whose execution and attempt ids differ, registers its node turns
    /// under the execution id (nothing is under the attempt id), and the in-process heartbeat
    /// prints the turn's details.
    #[tokio::test(start_paused = true)]
    async fn a_local_workflow_registers_under_its_execution_id_and_beats_in_detail() {
        use futures::StreamExt;
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        assert_ne!(identity.execution_id.as_str(), identity.attempt_id.as_str());
        let board = Arc::new(bridge_core::turn_liveness::TurnLivenessBoard::default());
        let executor =
            bridge_workflow::executor::WorkflowExecutor::new(Arc::new(BoardRegisteringRegistry {
                backend: Arc::new(BoardRegisteringBackend {
                    board: board.clone(),
                    staged: std::sync::Mutex::new(None),
                }),
            }));
        let graph = Arc::new(bridge_workflow::graph::WorkflowGraph {
            id: bridge_core::ids::WorkflowId::parse("review").unwrap(),
            nodes: vec![bridge_workflow::graph::WorkflowNode {
                model: None,
                effort: None,
                mode: None,
                id: bridge_core::ids::NodeId::parse("only").unwrap(),
                agent: bridge_core::ids::AgentId::parse("codex").unwrap(),
                prompt_template: "{{input}}".into(),
                inputs: vec![],
                retry: None,
                harvest_sanitization: None,
            }],
            panel: None,
            controls: None,
        });
        let observer_key = super::local_workflow_observer_key(&identity);
        assert_eq!(observer_key, identity.execution_id.as_str());
        let stream = executor.run_with_context(
            graph,
            "go".into(),
            identity.run_id().to_string(),
            tokio_util::sync::CancellationToken::new(),
            bridge_workflow::executor::WorkflowRunContext {
                observer_key: Some(observer_key.clone()),
                ..bridge_workflow::executor::WorkflowRunContext::default()
            },
        );
        let stderr = CapturedStderr::default();
        let beat = heartbeat::run_heartbeat(
            Duration::from_secs(60),
            heartbeat::board_poller(board.clone(), observer_key.clone()),
            None,
            stderr.clone(),
        );
        let during = async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            (
                board.snapshot(&observer_key).len(),
                board.snapshot(identity.attempt_id.as_str()).len(),
            )
        };

        let (events, during) = tokio::select! {
            ran = async { tokio::join!(stream.collect::<Vec<_>>(), during) } => ran,
            _ = beat => unreachable!("the heartbeat never ends on its own"),
        };

        assert!(events.iter().all(Result::is_ok), "{events:?}");
        assert_eq!(during, (1, 0), "registered under the execution id only");
        assert_eq!(board.turn_count(), 0, "the finished turn left the board");
        let lines = String::from_utf8(stderr.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            lines,
            "[heartbeat] elapsed=1m00s turns=1 agent=codex last_activity=55s \
             open_tool=\"cargo test\" tool_kind=execute tool_age=55s silence=off\n"
        );
    }

    #[test]
    fn parse_run_workflow_args_session_cwd() {
        let args: Vec<String> = ["wf", "--input", "in.md", "--session-cwd", "/work/repo"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let (id, input, _out, _cfg, scwd, serve, _url, context, strict_brief, silence) =
            super::parse_run_workflow_args(&args).unwrap();
        assert_eq!(id, "wf");
        assert_eq!(input, std::path::PathBuf::from("in.md"));
        assert_eq!(scwd.as_deref(), Some("/work/repo"));
        assert!(!serve);
        assert!(context.is_none());
        assert!(!strict_brief);
        assert!(silence.is_none(), "an absent --silence-cutoff inherits");
    }

    #[test]
    fn parse_run_workflow_args_no_session_cwd_is_none() {
        let args: Vec<String> = ["wf", "--input", "in.md"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let (_id, _input, _out, _cfg, scwd, _serve, _url, _context, _strict_brief, _silence) =
            super::parse_run_workflow_args(&args).unwrap();
        assert!(scwd.is_none());
    }

    #[test]
    fn parse_run_workflow_args_strict_brief_flag() {
        let args: Vec<String> = ["wf", "--input", "in.md", "--strict-brief"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let (_id, _input, _out, _cfg, _scwd, _serve, _url, _context, strict_brief, _silence) =
            super::parse_run_workflow_args(&args).unwrap();
        assert!(strict_brief);
    }

    #[test]
    fn run_workflow_context_requires_serve() {
        let args: Vec<String> = ["wf", "--input", "in.md", "--context", "C"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let err = super::parse_run_workflow_args(&args)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("--context requires --serve"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn run_workflow_url_requires_serve() {
        let args: Vec<String> = ["wf", "--input", "in.md", "--url", "http://127.0.0.1:9090"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let err = super::parse_run_workflow_args(&args)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("--url requires --serve"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn run_workflow_config_rejected_with_serve() {
        let args: Vec<String> = [
            "--serve",
            "--context",
            "C",
            "--config",
            "local.toml",
            "wf",
            "--input",
            "in.md",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let err = super::parse_run_workflow_args(&args)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("--config cannot be used with --serve"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn run_workflow_serve_flags_before_workflow_id() {
        let args: Vec<String> = ["--serve", "--context", "C", "wf", "--input", "in.md"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let (id, input, _out, _cfg, scwd, serve, url, context, strict_brief, silence) =
            super::parse_run_workflow_args(&args).unwrap();
        assert_eq!(id, "wf");
        assert_eq!(input, std::path::PathBuf::from("in.md"));
        assert!(scwd.is_none());
        assert!(serve);
        assert_eq!(url, "http://127.0.0.1:8080");
        assert_eq!(context.as_deref(), Some("C"));
        assert!(!strict_brief);
        assert!(silence.is_none());
    }

    #[test]
    fn run_workflow_serve_requires_context() {
        let args: Vec<String> = ["--serve", "wf", "--input", "in.md"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let err = super::parse_run_workflow_args(&args)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("--serve requires --context"),
            "unexpected error: {err}"
        );
    }

    /// Activity liveness I2a: `--silence-cutoff` goes through the shared checked parser. 30 days
    /// is accepted; 30 days + 1 s and `u64::MAX` are refused; `off` (and `0`) is an explicit off,
    /// never an absent flag.
    #[test]
    fn run_workflow_silence_cutoff_flag_goes_through_the_shared_checked_parser() {
        use bridge_core::turn_liveness::LivenessOverrideV1;
        let parse = |value: &str| {
            let args: Vec<String> = ["wf", "--input", "in.md", "--silence-cutoff", value]
                .iter()
                .map(|s| s.to_string())
                .collect();
            super::parse_run_workflow_args(&args)
                .map(|parsed| parsed.9)
                .map_err(|error| error.to_string())
        };
        assert_eq!(parse("900"), Ok(Some(LivenessOverrideV1::Ms(900_000))));
        assert_eq!(
            parse("2592000"),
            Ok(Some(LivenessOverrideV1::Ms(2_592_000_000))),
            "30 days is the longest accepted duration"
        );
        assert_eq!(parse("off"), Ok(Some(LivenessOverrideV1::Off)));
        assert_eq!(parse("0"), Ok(Some(LivenessOverrideV1::Off)));
        let max = u64::MAX.to_string();
        for refused in [
            "2592001",
            max.as_str(),
            "18446744073709551616",
            "-1",
            "30m",
            "OFF",
            "",
        ] {
            let Err(error) = parse(refused) else {
                panic!("--silence-cutoff {refused:?} must be refused");
            };
            assert!(error.contains("--silence-cutoff"), "{refused:?}: {error}");
        }
        let missing: Vec<String> = ["wf", "--input", "in.md", "--silence-cutoff"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(super::parse_run_workflow_args(&missing)
            .unwrap_err()
            .to_string()
            .contains("--silence-cutoff requires a value"));
    }

    /// A served workflow takes its controls from the server's config; the flag would be ignored.
    #[test]
    fn run_workflow_silence_cutoff_is_refused_with_serve() {
        let args: Vec<String> = [
            "--serve",
            "--context",
            "C",
            "wf",
            "--input",
            "in.md",
            "--silence-cutoff",
            "900",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let err = super::parse_run_workflow_args(&args)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("--silence-cutoff cannot be used with --serve"),
            "unexpected error: {err}"
        );
    }

    /// Drive `run_workflow_serve_client` against a wiremock `serve` that returns
    /// a completed SSE stream, and capture the request it POSTs. Returns
    /// `(authorization_present, a2a_version_header, body)`.
    async fn capture_streaming_request(
        context: &str,
        session_cwd: Option<&str>,
    ) -> (bool, Option<String>, serde_json::Value) {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(stream_response_sse(terminal_update(
                        a2a::TaskState::Completed,
                    ))),
            )
            .mount(&server)
            .await;
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        super::run_workflow_serve_client(
            "wf",
            "hello",
            None,
            &server.uri(),
            context,
            session_cwd,
            &identity,
            None,
        )
        .await
        .unwrap();
        let reqs = server.received_requests().await.unwrap();
        let req = &reqs[0];
        let auth_present = req.headers.get("authorization").is_some();
        let version = req
            .headers
            .get("a2a-version")
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        (auth_present, version, body)
    }

    #[tokio::test]
    async fn serve_client_builds_streaming_message() {
        let (auth_present, version, body) =
            capture_streaming_request("C", Some("/work/repo")).await;
        // Headers: A2A-Version present, Authorization ABSENT (loopback).
        assert_eq!(version.as_deref(), Some("1.0"), "A2A-Version header");
        assert!(!auth_present, "loopback must send no Authorization header");
        // Envelope + message shape (G-C1 allowed delta).
        assert_eq!(body["method"], a2a::methods::SEND_STREAMING_MESSAGE);
        let message = &body["params"]["message"];
        assert_eq!(message["contextId"], "C");
        assert!(
            message["taskId"].as_str().is_some_and(|s| !s.is_empty()),
            "taskId missing from {body}"
        );
        assert_eq!(message["metadata"]["a2a-bridge.skill"], "wf");
        assert_eq!(message["metadata"]["a2a-bridge.cwd"], "/work/repo");
        assert_eq!(message["parts"][0]["text"], "hello");
        // Allowed-delta additions: messageId + role "ROLE_USER".
        assert!(
            message["messageId"].as_str().is_some_and(|s| !s.is_empty()),
            "messageId missing from {message}"
        );
        assert_eq!(message["role"], "ROLE_USER");
        // parts[0] loses `kind: text` (server is lenient).
        assert!(
            message["parts"][0].get("kind").is_none(),
            "parts[0].kind must be absent, got {message}"
        );
    }

    #[tokio::test]
    async fn serve_client_requests_have_distinct_task_ids() {
        let (_a, _v, first) = capture_streaming_request("C", None).await;
        let (_a2, _v2, second) = capture_streaming_request("C", None).await;
        assert_ne!(
            first["params"]["message"]["taskId"],
            second["params"]["message"]["taskId"]
        );
    }

    fn stream_response_sse(resp: a2a::StreamResponse) -> String {
        format!("data: {}\n\n", serde_json::to_string(&resp).unwrap())
    }

    fn artifact_update(text: &str) -> a2a::StreamResponse {
        a2a::StreamResponse::ArtifactUpdate(a2a::TaskArtifactUpdateEvent {
            task_id: "task-1".to_string(),
            context_id: "C".to_string(),
            artifact: a2a::Artifact {
                artifact_id: a2a::new_artifact_id(),
                name: Some("output".to_string()),
                description: None,
                parts: vec![a2a::Part::text(text)],
                metadata: None,
                extensions: None,
            },
            append: None,
            last_chunk: Some(true),
            metadata: None,
        })
    }

    fn terminal_update(state: a2a::TaskState) -> a2a::StreamResponse {
        a2a::StreamResponse::StatusUpdate(a2a::TaskStatusUpdateEvent {
            task_id: "task-1".to_string(),
            context_id: "C".to_string(),
            status: a2a::TaskStatus {
                state,
                message: None,
                timestamp: None,
            },
            metadata: None,
        })
    }

    async fn run_workflow_with_fake_serve(
        body: String,
    ) -> Result<(String, Result<(), String>), BoxError> {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(body),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.md");
        let out = dir.path().join("out.md");
        std::fs::write(
            &input,
            "---\ntask-type: freeform\n---\nCustom workflow brief\n",
        )
        .unwrap();
        let args: Vec<String> = vec![
            "--serve".into(),
            "--url".into(),
            server.uri(),
            "--context".into(),
            "C".into(),
            "wf".into(),
            "--input".into(),
            input.to_string_lossy().to_string(),
            "--out".into(),
            out.to_string_lossy().to_string(),
        ];
        let result = super::run_workflow_cmd(&args)
            .await
            .map_err(|err| err.to_string());
        let output = std::fs::read_to_string(out).unwrap_or_default();
        Ok((output, result))
    }

    #[tokio::test]
    async fn run_workflow_serve_completed_writes_artifact_and_exits_zero() {
        let body = format!(
            "{}{}",
            stream_response_sse(artifact_update("done")),
            stream_response_sse(terminal_update(a2a::TaskState::Completed))
        );
        let (output, result) = run_workflow_with_fake_serve(body).await.unwrap();
        assert!(result.is_ok(), "unexpected error: {result:?}");
        assert_eq!(output, "done");
    }

    #[tokio::test]
    async fn run_workflow_serve_failed_terminal_is_nonzero() {
        let body = stream_response_sse(terminal_update(a2a::TaskState::Failed));
        let (_output, result) = run_workflow_with_fake_serve(body).await.unwrap();
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn run_workflow_serve_canceled_terminal_is_nonzero() {
        let body = stream_response_sse(terminal_update(a2a::TaskState::Canceled));
        let (_output, result) = run_workflow_with_fake_serve(body).await.unwrap();
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn run_workflow_serve_jsonrpc_error_is_nonzero_without_sse_parse() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json")
                    .set_body_json(serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "error": {
                            "code": -32000,
                            "message": "HandleBusy"
                        }
                    })),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.md");
        std::fs::write(
            &input,
            "---\ntask-type: freeform\n---\nCustom workflow brief\n",
        )
        .unwrap();
        let args: Vec<String> = vec![
            "--serve".into(),
            "--url".into(),
            server.uri(),
            "--context".into(),
            "C".into(),
            "wf".into(),
            "--input".into(),
            input.to_string_lossy().to_string(),
        ];
        let err = super::run_workflow_cmd(&args)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("HandleBusy"), "unexpected error: {err}");
    }

    // ---- T-C3: run-workflow --serve terminal/artifact/frame characterization ----

    /// A `StatusUpdate(Completed)` that still carries a `message` — under the
    /// CLI's `message.is_none()` gate this is NOT terminal.
    fn completed_with_message(text: &str) -> a2a::StreamResponse {
        a2a::StreamResponse::StatusUpdate(a2a::TaskStatusUpdateEvent {
            task_id: "task-1".to_string(),
            context_id: "C".to_string(),
            status: a2a::TaskStatus {
                state: a2a::TaskState::Completed,
                message: Some(a2a::Message::new(
                    a2a::Role::User,
                    vec![a2a::Part::text(text)],
                )),
                timestamp: None,
            },
            metadata: None,
        })
    }

    #[tokio::test]
    async fn run_workflow_serve_concatenates_artifacts_in_arrival_order() {
        // (a) "A" + "B" + Completed → output "AB".
        let body = format!(
            "{}{}{}",
            stream_response_sse(artifact_update("A")),
            stream_response_sse(artifact_update("B")),
            stream_response_sse(terminal_update(a2a::TaskState::Completed)),
        );
        let (output, result) = run_workflow_with_fake_serve(body).await.unwrap();
        assert!(result.is_ok(), "unexpected error: {result:?}");
        assert_eq!(output, "AB");
    }

    #[tokio::test]
    async fn run_workflow_serve_artifact_then_eof_without_terminal_errors() {
        // (b) artifact + EOF with no terminal status → hard error.
        let body = stream_response_sse(artifact_update("partial"));
        let (_output, result) = run_workflow_with_fake_serve(body).await.unwrap();
        let err = result.unwrap_err();
        assert!(
            err.contains("stream ended without terminal status"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn run_workflow_serve_completed_with_message_is_not_terminal() {
        // (c) Completed WITH a message → not terminal (message.is_none() gate),
        // so the stream ends without a recorded terminal status — same as (b).
        let body = stream_response_sse(completed_with_message("still working"));
        let (_output, result) = run_workflow_with_fake_serve(body).await.unwrap();
        let err = result.unwrap_err();
        assert!(
            err.contains("stream ended without terminal status"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn run_workflow_serve_bad_frame_is_hard_error() {
        // (d) undecodable SSE `data:` payload → hard error, preserved verbatim.
        let body = "data: this is not valid json\n\n".to_string();
        let (_output, result) = run_workflow_with_fake_serve(body).await.unwrap();
        let err = result.unwrap_err();
        assert!(
            err.contains("bad SSE data frame"),
            "unexpected error: {err}"
        );
    }

    // ---- §6#2: `task watch --from` transport (Last-Event-ID + typed method) ----

    async fn task_watch_capture(id: &str, from: Option<i64>) -> serde_json::Value {
        let server = wiremock::MockServer::start().await;
        // One SSE event carrying an `id:` line so the resume path is exercised.
        let frame = format!(
            "id: 7\ndata: {}\n\n",
            serde_json::to_string(&terminal_update(a2a::TaskState::Completed)).unwrap()
        );
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(frame),
            )
            .mount(&server)
            .await;
        super::task_watch_cmd(&server.uri(), id, from)
            .await
            .unwrap();
        let reqs = server.received_requests().await.unwrap();
        let req = &reqs[0];
        let last_event_id = req
            .headers
            .get("last-event-id")
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        serde_json::json!({
            "last_event_id": last_event_id,
            "method": body["method"],
            "params": body["params"],
        })
    }

    #[tokio::test]
    async fn task_watch_sends_last_event_id_when_from_set() {
        let captured = task_watch_capture("task-1", Some(7)).await;
        assert_eq!(
            captured["last_event_id"], "7",
            "Last-Event-ID must be sent when --from is set"
        );
        // Uses the typed method constant, not a hardcoded "SubscribeToTask".
        assert_eq!(captured["method"], a2a::methods::SUBSCRIBE_TO_TASK);
        assert_eq!(captured["params"]["id"], "task-1");
    }

    #[tokio::test]
    async fn task_watch_omits_last_event_id_without_from() {
        let captured = task_watch_capture("task-1", None).await;
        assert!(
            captured["last_event_id"].is_null(),
            "Last-Event-ID must be absent without --from, got {captured}"
        );
    }

    #[test]
    fn models_match_filters_values_preserving_probe_shape() {
        use bridge_core::catalog::AgentCaps;
        let args: Vec<_> = [
            "--agent", "opencode", "--match", "GO/KIMI", "--match", "deepseek", "--json",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let parsed = parse_models_args(&args).unwrap();
        assert_eq!(parsed.matches, ["GO/KIMI", "deepseek"]);
        assert!(parse_models_args(&["--match".into()]).is_err());
        let mut report = catalog_probe::CatalogProbeReport {
            catalog: Default::default(),
            failures: Default::default(),
        };
        report.catalog.insert(
            "opencode".into(),
            AgentCaps {
                current_model: Some("other".into()),
                models: vec![
                    "opencode-go/kimi-k3".into(),
                    "opencode-go/deepseek-v4-pro".into(),
                    "other".into(),
                ],
                model_configurable: true,
                effort_levels: vec!["high".into()],
                modes: vec!["code".into()],
                current_mode: Some("code".into()),
                fork: false,
            },
        );
        let entries = vec![("opencode".into(), acp_entry("opencode"))];
        let all = catalog_report_to_json(&entries, &report, &[]);
        let matched = catalog_report_to_json(&entries, &report, &parsed.matches);
        assert_eq!(
            matched["opencode"]["models"],
            serde_json::json!(["opencode-go/kimi-k3", "opencode-go/deepseek-v4-pro"])
        );
        let empty = catalog_report_to_json(&entries, &report, &["no-match".into()]);
        assert_eq!(empty["opencode"]["models"], serde_json::json!([]));
        for key in [
            "current",
            "model_configurable",
            "effort",
            "modes",
            "current_mode",
        ] {
            assert_eq!(empty["opencode"][key], all["opencode"][key]);
            assert_eq!(matched["opencode"][key], all["opencode"][key]);
        }
        filter_catalog_models(&mut report.catalog, &parsed.matches);
        assert_eq!(report.catalog["opencode"].models.len(), 2);
        filter_catalog_models(&mut report.catalog, &["absent".into()]);
        assert!(report.catalog["opencode"].models.is_empty());
        assert!(
            report.failures.is_empty(),
            "no match is still an available probe"
        );
    }

    // ---- T10: `models` subcommand arg-parsing ----

    #[test]
    fn parse_models_args_flags() {
        let args: Vec<String> = ["--agent", "codex", "--json"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let parsed = super::parse_models_args(&args).unwrap();
        assert_eq!(parsed.agent.as_deref(), Some("codex"));
        assert!(parsed.json && parsed.config.is_none());
    }

    #[test]
    fn parse_models_args_config_and_defaults() {
        let args: Vec<String> = ["--config", "x.toml"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let parsed = super::parse_models_args(&args).unwrap();
        assert_eq!(parsed.config.as_deref(), Some("x.toml"));
        assert!(!parsed.json && parsed.agent.is_none());
    }

    #[test]
    fn parse_models_args_rejects_unknown_flag() {
        let args = vec!["--bogus".to_string()];
        assert!(super::parse_models_args(&args).is_err());
    }

    #[test]
    fn implement_input_arg_parse() {
        let a: Vec<String> = [
            "--input",
            "task.md",
            "--repo",
            "/src/repo",
            "--base-ref",
            "main",
            "--config",
            "c.toml",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let p = super::parse_implement_args(&a).unwrap();
        match p.mode {
            ImplementMode::Fresh {
                input,
                repo,
                base_ref,
                workflow,
            } => {
                assert_eq!(input, "task.md");
                assert_eq!(repo, std::path::PathBuf::from("/src/repo"));
                assert_eq!(base_ref.as_deref(), Some("main"));
                assert_eq!(workflow, "implement-edit");
            }
            ImplementMode::Resume { .. } => panic!("expected Fresh"),
        }
        assert_eq!(p.config, std::path::PathBuf::from("c.toml"));
        assert_eq!(p.depth, None);
        assert!(!p.strict_brief);

        let stdin = super::parse_implement_args(&[
            "--input".into(),
            "-".into(),
            "--repo".into(),
            "/src/repo".into(),
        ])
        .unwrap();
        match stdin.mode {
            ImplementMode::Fresh { input, .. } => assert_eq!(input, "-"),
            ImplementMode::Resume { .. } => panic!("expected Fresh"),
        }

        assert!(super::parse_implement_args(&[
            "legacy positional task".into(),
            "--repo".into(),
            "/src/repo".into(),
        ])
        .is_err());
    }

    #[test]
    fn parse_implement_args_strict_brief_flag() {
        let parsed = super::parse_implement_args(&[
            "--input".into(),
            "task.md".into(),
            "--repo".into(),
            "/r".into(),
            "--strict-brief".into(),
        ])
        .unwrap();
        assert!(parsed.strict_brief);
    }

    #[test]
    fn parse_implement_args_requires_input_and_repo() {
        // --repo alone is missing --input.
        assert!(super::parse_implement_args(&["--repo".into(), "/r".into()]).is_err());
        // --input present but no --repo.
        assert!(super::parse_implement_args(&["--input".into(), "task.md".into()]).is_err());
    }

    #[test]
    fn parse_implement_fresh_and_resume() {
        let fresh = super::parse_implement_args(&[
            "--input".into(),
            "task.md".into(),
            "--repo".into(),
            "/r".into(),
            "--config".into(),
            "/c.toml".into(),
        ])
        .unwrap();
        match fresh.mode {
            ImplementMode::Fresh { input, repo, .. } => {
                assert_eq!(input, "task.md");
                assert_eq!(repo, std::path::PathBuf::from("/r"));
            }
            ImplementMode::Resume { .. } => panic!("expected Fresh"),
        }
        assert_eq!(fresh.config, std::path::PathBuf::from("/c.toml"));
        assert_eq!(fresh.depth, None);
        assert!(!fresh.strict_brief);

        let res = super::parse_implement_args(&["--resume".into(), "impl-1-ab".into()]).unwrap();
        match res.mode {
            ImplementMode::Resume { resume_id } => assert_eq!(resume_id, "impl-1-ab"),
            ImplementMode::Fresh { .. } => panic!("expected Resume"),
        }
        assert_eq!(res.depth, None);
    }

    #[test]
    fn parse_implement_resume_rejects_repo() {
        assert!(super::parse_implement_args(&[
            "--resume".into(),
            "x".into(),
            "--repo".into(),
            "/r".into()
        ])
        .is_err());
        assert!(super::parse_implement_args(&["--input".into(), "task.md".into()]).is_err());
    }

    #[test]
    fn implement_input_writes_body_sans_frontmatter() {
        let raw = valid_implement_task_spec();
        let spec = bridge_core::task_spec::validate_input(raw).unwrap();
        let root = temp_task_spec_path("implement-body");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        super::write_implement_task_file(&root, &spec).unwrap();

        let written = std::fs::read_to_string(root.join(".git").join("A2A_TASK.md")).unwrap();
        assert_eq!(written, bridge_core::task_spec::body(&spec));
        assert!(written.starts_with("# Add task-spec CLI"));
        assert!(!written.contains("task-type: implement"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn review_sizing_diff_args_force_rename_detection() {
        let args = super::review_sizing_diff_args("base", "head");
        assert!(args.iter().any(|a| a == "--find-renames"));
        assert!(args.iter().any(|a| a == "core.quotePath=false"));
        assert!(args.iter().any(|a| a == "core.fsmonitor=false"));
        assert_eq!(args.last().map(String::as_str), Some("base..head"));
    }

    #[test]
    fn parse_implement_depth_flag() {
        let a = review::Depth::parse_flag("light").unwrap();
        assert_eq!(a, review::Depth::Forced(review::Tier::Light));
        assert_eq!(
            review::Depth::parse_flag("standard").unwrap(),
            review::Depth::Forced(review::Tier::Standard)
        );
        assert_eq!(
            review::Depth::parse_flag("thorough").unwrap(),
            review::Depth::Forced(review::Tier::Thorough)
        );
        assert_eq!(
            review::Depth::parse_flag("auto").unwrap(),
            review::Depth::Auto
        );
        assert!(review::Depth::parse_flag("bogus").is_err());
    }

    #[test]
    fn parse_implement_args_threads_depth_thorough() {
        // Integration: --depth thorough flows through the arg parser to Some(Forced(Thorough)).
        let a: Vec<String> = ["--input", "task.md", "--repo", "/r", "--depth", "thorough"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let p = super::parse_implement_args(&a).unwrap();
        assert_eq!(p.depth, Some(review::Depth::Forced(review::Tier::Thorough)));
        // an unknown --depth value is rejected.
        let bad: Vec<String> = ["--input", "task.md", "--repo", "/r", "--depth", "bogus"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(super::parse_implement_args(&bad).is_err());
    }

    #[test]
    fn parse_implement_args_lang_flag() {
        let a = |extra: &[&str]| -> Vec<String> {
            let mut v = vec![
                "--input".to_string(),
                "task.md".to_string(),
                "--repo".to_string(),
                "/r".to_string(),
            ];
            v.extend(extra.iter().map(|s| s.to_string()));
            v
        };
        let p = super::parse_implement_args(&a(&["--lang", "go"])).unwrap();
        assert_eq!(p.lang, LangArg::Explicit("go".into()));
        let p = super::parse_implement_args(&a(&["--lang", "none"])).unwrap();
        assert_eq!(p.lang, LangArg::None);
        let p = super::parse_implement_args(&a(&[])).unwrap();
        assert_eq!(p.lang, LangArg::Auto);
        // --resume must NOT accept --lang (leaves it erroring on unknown flags)
        assert!(super::parse_implement_args(&[
            "--resume".into(),
            "x".into(),
            "--lang".into(),
            "go".into(),
        ])
        .is_err());
    }

    #[test]
    fn select_profile_explicit_go_finds_profile() {
        let toml = r#"
default = "a"
[server]
addr = "127.0.0.1:8080"
[[agents]]
id = "a"
cmd = "codex-acp"
[[languages]]
id = "go"
fetch = "go mod download"
warm_cache = "a2a-impl-lsp-cache-go"
dep_cache_path = "/gopath"
verify_cache_path = "/cache"
[[languages.verify]]
name = "build"
cmd = "go build ./..."
"#;
        let cfg = config::RegistryConfig::parse(toml).expect("parses");
        let p = super::select_profile(
            &cfg,
            &LangArg::Explicit("go".into()),
            std::path::Path::new("/"),
        )
        .expect("ok");
        assert!(p.is_some());
        assert_eq!(p.unwrap().id, "go");
    }

    #[test]
    fn select_profile_explicit_bogus_errors() {
        let toml = r#"
default = "a"
[server]
addr = "127.0.0.1:8080"
[[agents]]
id = "a"
cmd = "codex-acp"
[[languages]]
id = "rust"
fetch = "cargo fetch --locked"
warm_cache = "a2a-impl-lsp-cache"
dep_cache_path = "/cargo"
verify_cache_path = "/cache"
[[languages.verify]]
name = "build"
cmd = "cargo build --locked"
"#;
        let cfg = config::RegistryConfig::parse(toml).expect("parses");
        let result = super::select_profile(
            &cfg,
            &LangArg::Explicit("bogus".into()),
            std::path::Path::new("/"),
        );
        assert!(result.is_err(), "bogus id must error");
    }

    #[test]
    fn select_profile_none_returns_option_none() {
        let toml = r#"
default = "a"
[server]
addr = "127.0.0.1:8080"
[[agents]]
id = "a"
cmd = "codex-acp"
[[languages]]
id = "rust"
fetch = "cargo fetch --locked"
warm_cache = "a2a-impl-lsp-cache"
dep_cache_path = "/cargo"
verify_cache_path = "/cache"
[[languages.verify]]
name = "build"
cmd = "cargo build --locked"
"#;
        let cfg = config::RegistryConfig::parse(toml).expect("parses");
        let result =
            super::select_profile(&cfg, &LangArg::None, std::path::Path::new("/")).expect("ok");
        assert!(result.is_none());
    }

    #[test]
    fn select_profile_auto_detects_rust_from_cargo_toml() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        let toml = r#"
default = "a"
[server]
addr = "127.0.0.1:8080"
[[agents]]
id = "a"
cmd = "codex-acp"
[[languages]]
id = "rust"
fetch = "cargo fetch --locked"
warm_cache = "a2a-impl-lsp-cache"
dep_cache_path = "/cargo"
verify_cache_path = "/cache"
[[languages.verify]]
name = "build"
cmd = "cargo build --locked"
"#;
        let cfg = config::RegistryConfig::parse(toml).expect("parses");
        let result = super::select_profile(&cfg, &LangArg::Auto, dir.path()).expect("ok");
        assert!(result.is_some());
        assert_eq!(result.unwrap().id, "rust");
    }

    #[test]
    fn select_profile_auto_empty_dir_errors() {
        let dir = tempfile::tempdir().unwrap();
        let toml = r#"
default = "a"
[server]
addr = "127.0.0.1:8080"
[[agents]]
id = "a"
cmd = "codex-acp"
[[languages]]
id = "rust"
fetch = "cargo fetch --locked"
warm_cache = "a2a-impl-lsp-cache"
dep_cache_path = "/cargo"
verify_cache_path = "/cache"
[[languages.verify]]
name = "build"
cmd = "cargo build --locked"
"#;
        let cfg = config::RegistryConfig::parse(toml).expect("parses");
        let result = super::select_profile(&cfg, &LangArg::Auto, dir.path());
        assert!(
            result.is_err(),
            "empty dir (no language markers) must error"
        );
    }

    #[test]
    fn resume_depth_precedence() {
        use review::{Depth, Tier};

        assert_eq!(
            super::resolve_resume_depth(None, Some("thorough")),
            Depth::Forced(Tier::Thorough)
        );
        assert_eq!(super::resolve_resume_depth(None, None), Depth::Auto);
        assert_eq!(
            super::resolve_resume_depth(Some(Depth::Auto), Some("thorough")),
            Depth::Auto
        );
        assert_eq!(
            super::resolve_resume_depth(Some(Depth::Forced(Tier::Light)), Some("thorough")),
            Depth::Forced(Tier::Light)
        );
    }

    // R11: the example containerized config (the `impl` ContainerRw agent + the implement-edit workflow)
    // parses, the workflow loads, into_snapshot succeeds, and Registry::new validates it — Docker-free.
    #[test]
    fn containerized_config_validates_with_implement_edit() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let raw =
            std::fs::read_to_string(root.join("examples/a2a-bridge.containerized.toml")).unwrap();
        let cfg = config::RegistryConfig::parse(&raw).unwrap();
        let wf = cfg.load_workflows(&root.join("examples")).unwrap();
        assert!(
            wf.contains_key(&bridge_core::ids::WorkflowId::parse("implement-edit").unwrap()),
            "implement-edit workflow loads"
        );
        assert!(
            wf.contains_key(&bridge_core::ids::WorkflowId::parse("implement-fix").unwrap()),
            "implement-fix workflow loads"
        );
        let snap = cfg.into_snapshot().unwrap();
        // Registry::new validates the snapshot WITHOUT spawning (lazy), so the real make_spawn_fn is never
        // called here — reuse it to avoid hand-rolling a typed no-op SpawnFn.
        let policy: std::sync::Arc<dyn bridge_core::ports::PolicyEngine> =
            std::sync::Arc::new(AutoPolicy);
        let run = bridge_core::run_identity::RunHandle {
            instance_id: "t".into(),
            host: "h".into(),
            lease: "/l/t.lock".into(),
            start: "0".into(),
        };
        let spawn = super::make_spawn_fn(
            policy,
            root.join("examples/a2a-bridge.containerized.toml"),
            run,
            None,
            120_000,
            None,
            None,
        );
        bridge_registry::registry::Registry::new_bound_observed(snap, spawn)
            .expect("containerized config (incl. the impl container_rw agent) validates");
    }

    #[test]
    fn depth_from_forced_str_maps_all_cases() {
        assert_eq!(
            review::Depth::from_forced_str(Some("light")),
            review::Depth::Forced(review::Tier::Light)
        );
        assert_eq!(
            review::Depth::from_forced_str(Some("standard")),
            review::Depth::Forced(review::Tier::Standard)
        );
        assert_eq!(
            review::Depth::from_forced_str(Some("thorough")),
            review::Depth::Forced(review::Tier::Thorough)
        );
        assert_eq!(review::Depth::from_forced_str(None), review::Depth::Auto);
        assert_eq!(
            review::Depth::from_forced_str(Some("bogus")),
            review::Depth::Auto
        );
    }

    #[test]
    fn reviewer_prompts_carry_line_by_line_and_git_archaeology() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../prompts");
        let reviewers = [
            "review-sol-risk.md",
            "review-implement.md",
            "review-implement-refine.md",
            "review-correctness.md",
            "review-architecture.md",
            "spec-review-rigor.md",
            "spec-review-rigor-refine.md",
            "spec-review-soundness.md",
            "spec-review-soundness-refine.md",
            "plan-review-exec.md",
            "plan-review-exec-refine.md",
            "plan-review-coverage.md",
            "plan-review-coverage-refine.md",
        ];
        for f in reviewers {
            let t = std::fs::read_to_string(dir.join(f)).unwrap();
            assert!(
                t.to_lowercase().contains("line-by-line"),
                "{f}: missing line-by-line clause"
            );
            assert!(
                t.contains("git blame") && t.contains("log -L"),
                "{f}: missing git archaeology"
            );
        }
        let ri = std::fs::read_to_string(dir.join("review-implement.md")).unwrap();
        assert!(
            ri.contains("prism") && ri.contains("nav_"),
            "review-implement missing prism block"
        );
        let synth = std::fs::read_to_string(dir.join("implement-review-light-synth.md")).unwrap();
        assert!(synth.contains("{{reviewer}}") && !synth.contains("{{reviewer_claude}}"));
        let refine = std::fs::read_to_string(dir.join("review-implement-refine.md")).unwrap();
        assert!(
            !refine.contains("VERDICT"),
            "review-implement-refine must not emit a VERDICT (synth decides)"
        );
    }

    #[test]
    fn resume_lang_arg_maps_all_cases() {
        assert_eq!(super::resume_lang_arg(&None), LangArg::Auto);
        assert_eq!(super::resume_lang_arg(&Some("none".into())), LangArg::None);
        assert_eq!(
            super::resume_lang_arg(&Some("rust".into())),
            LangArg::Explicit("rust".into())
        );
    }

    fn lsp_spec(env: Vec<(String, String)>) -> bridge_core::mcp::McpServerSpec {
        bridge_core::mcp::McpServerSpec {
            name: "lsp".into(),
            command: "/usr/local/bin/lsp-mcp".into(),
            args: vec![],
            env: env
                .into_iter()
                .map(|(name, value)| (name, value.into()))
                .collect(),
        }
    }

    fn prism_spec() -> bridge_core::mcp::McpServerSpec {
        bridge_core::mcp::McpServerSpec {
            name: "prism".into(),
            command: "/opt/prism".into(),
            args: vec![],
            env: vec![("RUST_LOG".into(), "warn".into())],
        }
    }

    #[test]
    fn apply_lsp_env_sets_env_and_overrides_same_key() {
        let mut specs = vec![
            lsp_spec(vec![
                ("LSP_MCP_LOG".into(), "/log".into()),
                ("CARGO_HOME".into(), "/old-cargo".into()),
            ]),
            prism_spec(),
        ];
        let profile_env = vec![
            ("CARGO_HOME".into(), "/cargo".into()),
            ("CARGO_NET_OFFLINE".into(), "true".into()),
        ];
        super::apply_lsp_env(&mut specs, &profile_env);
        let lsp = specs.iter().find(|s| s.name == "lsp").unwrap();
        assert!(lsp
            .env
            .iter()
            .any(|(k, v)| k == "LSP_MCP_LOG" && v.resolved_value() == "/log"));
        assert!(
            lsp.env
                .iter()
                .any(|(k, v)| k == "CARGO_HOME" && v.resolved_value() == "/cargo"),
            "profile must override existing CARGO_HOME"
        );
        assert!(
            lsp.env
                .iter()
                .any(|(k, v)| k == "CARGO_NET_OFFLINE" && v.resolved_value() == "true"),
            "profile must add CARGO_NET_OFFLINE"
        );
        // EXACT order: profile env first (CARGO_*), then the config's non-overridden entry (LSP_MCP_LOG),
        // and the overridden CARGO_HOME appears ONCE with the profile value -- byte-for-byte with the
        // pre-move render order (CARGO_* before LSP_MCP_LOG).
        assert_eq!(
            lsp.env,
            vec![
                ("CARGO_HOME".into(), "/cargo".into()),
                ("CARGO_NET_OFFLINE".into(), "true".into()),
                ("LSP_MCP_LOG".into(), "/log".into()),
            ]
        );
        // prism untouched
        let prism = specs.iter().find(|s| s.name == "prism").unwrap();
        assert_eq!(prism.env, vec![("RUST_LOG".into(), "warn".into())]);
    }

    #[test]
    fn apply_lsp_env_no_op_when_no_lsp_spec() {
        let mut specs = vec![prism_spec()];
        super::apply_lsp_env(&mut specs, &[("CARGO_HOME".into(), "/cargo".into())]);
        assert_eq!(specs[0].env, vec![("RUST_LOG".into(), "warn".into())]);
    }

    #[test]
    fn drop_lsp_removes_only_lsp_spec() {
        let mut specs = vec![lsp_spec(vec![]), prism_spec()];
        super::drop_lsp(&mut specs);
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].name, "prism");
    }

    #[test]
    fn apply_warm_lsp_injects_env_mounts_and_target_vol() {
        // NOTE: the hardcoded `rust_profile()` has EMPTY lsp_env (profile.rs:119) — the real lsp_env lives on
        // the CONFIG profile (containerized.toml). So build a profile WITH lsp_env populated via `from_parts`.
        // `McpServerSpec.env` and `LanguageProfile.lsp_env` are BOTH `Vec<(String, String)>` (mcp.rs:18,
        // profile.rs:50). `lsp_env` is private → must use the constructor.
        let p = bridge_core::profile::LanguageProfile::from_parts(
            "rust".into(),
            "cargo fetch --locked".into(),
            "a2a-impl-lsp-cache".into(),
            "/cargo".into(),       // dep_cache_path → the Lsp-ctx mount target
            "/cache/cargo".into(), // verify_cache_path (unused here)
            vec![],                // fetch_env
            vec![
                // lsp_env (the thing under test)
                ("CARGO_HOME".into(), "/cargo".into()),
                ("CARGO_NET_OFFLINE".into(), "true".into()),
            ],
            vec![
                ("CARGO_HOME".into(), "/cargo".into()),
                ("CARGO_NET_OFFLINE".into(), "true".into()),
            ], // writer_env
            vec![], // verify_env
            None,   // image
            vec![], // verify_commands
        );
        let mut mcp = vec![bridge_core::mcp::McpServerSpec {
            name: "lsp".into(),
            command: "/usr/local/bin/lsp-mcp".into(),
            args: vec!["--repo".into(), "{cwd}".into()],
            env: vec![],
        }];
        let mut vols: Vec<String> = vec![];
        super::apply_warm_lsp(
            &mut mcp,
            &mut vols,
            Some(&p),
            Some("warmvol"),
            std::path::Path::new("/tmp/repo"),
        );
        // env injected onto the lsp spec (tuple access — env is Vec<(String,String)>)
        assert!(
            mcp[0].env.iter().any(|(k, _)| k == "CARGO_HOME"),
            "lsp env missing CARGO_HOME: {:?}",
            mcp[0].env
        );
        // warm dep cache mounted (because warm vol is Some) + the per-repo target vol mounted
        assert!(
            vols.iter().any(|v| v.contains("warmvol")),
            "missing /cargo mount: {vols:?}"
        );
        assert!(
            vols.iter().any(|v| v.ends_with(":/lsp-target")),
            "missing /lsp-target mount: {vols:?}"
        );
    }

    #[test]
    fn apply_warm_writer_env_wraps_agent_only_when_cache_exists() {
        let p = bridge_core::profile::LanguageProfile::from_parts(
            "rust".into(),
            "cargo fetch --locked".into(),
            "a2a-impl-lsp-cache".into(),
            "/cargo".into(),
            "/cache".into(),
            vec![],
            vec![("LSP_ONLY".into(), "yes".into())],
            vec![
                ("CARGO_HOME".into(), "/cargo".into()),
                ("CARGO_NET_OFFLINE".into(), "true".into()),
            ],
            vec![],
            None,
            vec![],
        );
        let mut cmd = "codex-acp".to_string();
        let mut args = vec!["-c".to_string(), "approval_policy=never".to_string()];
        super::apply_warm_writer_env(&mut cmd, &mut args, Some(&p), Some("warmvol"));
        assert_eq!(cmd, "env");
        assert_eq!(
            args,
            vec![
                "--",
                "CARGO_HOME=/cargo",
                "CARGO_NET_OFFLINE=true",
                "codex-acp",
                "-c",
                "approval_policy=never",
            ]
        );

        let mut cold_cmd = "codex-acp".to_string();
        let mut cold_args = vec!["--flag".to_string()];
        super::apply_warm_writer_env(&mut cold_cmd, &mut cold_args, Some(&p), None);
        assert_eq!(cold_cmd, "codex-acp");
        assert_eq!(cold_args, vec!["--flag"]);
    }
}

#[cfg(test)]
use local_fallback_fixture::direct as fallback_billing_fixture;
#[cfg(test)]
#[tokio::test]
async fn production_billing_per_visited_candidate() {
    use bridge_core::{ids::AttemptIdentity, routing::BillingModeV1, task_store::TaskStore};
    for (surface, target, mapped) in [
        ("FanoutSse", "success", true),
        ("Fanout", "success", true),
        ("Fanout", "setup", true),
        ("Fanout", "success", false),
        ("SendMessage", "success", true),
        ("SendStreamingMessage", "success", true),
        ("Mcp", "success", true),
        ("SendMessage", "setup", true),
        ("SendMessage", "success", false),
    ] {
        let identities: Vec<_> = ["source", "target"]
            .into_iter()
            .filter(|name| mapped || *name == "source")
            .map(|name| bridge_core::routing::BillingIdentityV1 {
                agent: bridge_core::ids::AgentId::parse(name).unwrap(),
                effective_model: "shared".into(),
                account_group: name.into(),
                billing_mode: if name == "source" {
                    BillingModeV1::Metered
                } else {
                    BillingModeV1::Subscription
                },
            })
            .collect();
        let billing = Arc::new(config::BillingProviderV1::new(identities.clone()));
        let mut f = fallback_billing_fixture::Fixture::with_billing(
            "shared-reject",
            target,
            false,
            false,
            false,
            billing.clone(),
        );
        let agents = ["source", "target", "last"]
            .map(|id| {
                format!(
                    "[[agents]]\nid={id:?}\ncmd=\"test-cmd\"\nmodel=\"shared\"\ncwd={:?}\n",
                    f.dir.path().join("scope").to_str().unwrap()
                )
            })
            .join("");
        let cfg = RegistryConfig::parse(&format!("default=\"source\"\n{agents}[registry]\nallowed_cmds=[\"test-cmd\"]\n[[routing.chains]]\nid=\"capacity\"\nsource={{agent=\"source\",model=\"shared\"}}\ncauses=[\"quota_exhausted\"]\nsteps=[{{agent=\"target\",model=\"shared\"}},{{agent=\"last\",model=\"shared\"}}]\n[server]\n")).unwrap();
        let registry = f.coordinator.registry();
        let admission = Arc::new(bridge_workflow::admission::WorkflowAdmissionV1::new(
            registry.clone(),
            Arc::new(bridge_workflow::admission::DirectWorkflowCheckoutPlannerV1),
            bridge_core::SessionCwd::parse(f.dir.path().to_str().unwrap()).unwrap(),
            None,
        ));
        f.coordinator = build_coordinator(
            &cfg,
            None,
            billing.clone(),
            f.coordinator.session_manager.clone(),
            Arc::new(bridge_workflow::executor::WorkflowExecutor::new(
                registry.clone(),
            )),
            Default::default(),
            f.store.clone(),
            f.store.clone(),
            f.coordinator.policy(),
            registry,
            Arc::new(bridge_coordinator::clock::SystemClock),
            None,
            None,
            Arc::new(bridge_observ::NoopObserver),
            3,
            false,
            512,
            Ok(f.store.clone()),
            admission,
            PermissionRegistry::new(),
            60,
        )
        .unwrap();
        let owner = AttemptIdentity::initial().unwrap();
        let call = async {
            if surface.starts_with("Fanout") {
                fallback_billing_fixture::Fixture::served_on(
                    f.served_server(true, Arc::new(bridge_a2a_outbound::StubDelegation))
                        .router(),
                    if surface == "FanoutSse" {
                        "SendStreamingMessage"
                    } else {
                        "SendMessage"
                    },
                    &owner,
                    None,
                )
                .await
            } else if surface == "Mcp" {
                f.call("run", None).await.to_string()
            } else {
                f.served(surface, &owner, None).await
            }
        };
        tokio::pin!(call);
        let early = tokio::select! {
            biased;
            _ = f.providers[0].cleanup.0.notified() => None,
            body = &mut call => Some(body),
        };
        assert_eq!(f.rows().len(), 1);
        // Reload the source mapping after its attempt start; the persisted identity is frozen.
        let registry = f.coordinator.registry();
        let mut changed = identities;
        changed[0].account_group = "changed".into();
        let mut snapshot = f.snapshot();
        snapshot.billing_identities = changed;
        billing.apply(registry.as_ref(), snapshot).await.unwrap();
        f.providers[0].cleanup.1.notify_one();
        let body = match early {
            Some(body) => body,
            None => call.await,
        };
        assert_eq!(body.contains("answer"), target == "success", "{body}");
        let rows = f.rows();
        assert_eq!(rows.len(), 2);
        assert_ne!(rows[0].id, rows[1].id);
        for row in &rows {
            if surface == "SendStreamingMessage" || surface == "FanoutSse" {
                assert_eq!(
                    row.attribution.run_attempt.as_deref(),
                    Some(owner.attempt_id.as_str())
                );
                assert_eq!(
                    row.attribution.execution.as_deref(),
                    Some(owner.execution_id.as_str())
                );
            }
            assert_eq!(row.attribution.effective_model.as_deref(), Some("shared"));
            let name = row.attribution.agent.as_str();
            assert_eq!(row.dispatched, name == "source" || target == "success");
            assert_eq!(
                row.attribution
                    .billing
                    .as_ref()
                    .map(|b| b.account_group.as_str()),
                (name == "source" || mapped).then_some(name)
            );
            if name == "target" && mapped {
                assert_eq!(
                    row.attribution.billing.as_ref().unwrap().billing_mode,
                    "subscription"
                );
            }
        }
        let reopened = bridge_store::sqlite::SqliteStore::open_history_read_only(
            &f.dir.path().join("tasks.sqlite"),
        )
        .unwrap();
        let summary = reopened
            .usage_summary_v1(&Default::default())
            .await
            .unwrap();
        assert_eq!(
            summary
                .buckets
                .iter()
                .map(|b| b.total_tokens.reported_sum)
                .sum::<u64>(),
            if target == "success" { 15 } else { 0 }
        );
        assert_eq!(
            f.providers[2]
                .setup
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }
}

#[cfg(test)]
#[path = "../tests/fallback_workflow.rs"]
mod local_fallback_fixture;
#[cfg(test)]
#[tokio::test]
async fn workflow_declared_fallback_local_and_retry_accounting() {
    local_fallback_fixture::local_activation(|args, registry, store| async move {
        run_workflow_with_registry(
            &args,
            Some(LocalWorkflowRegistryOverride {
                registry,
                store,
                history_reservation_error: None,
                cancellation: None,
                events: None,
            }),
        )
        .await
        .map_err(|e| e.to_string())
    })
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn workflow_declared_fallback_served_client_with_envelope_context() {
    local_fallback_fixture::served_cli_activation(|args| async move {
        run_workflow_cmd(&args).await.map_err(|e| e.to_string())
    })
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn round4_history_degradation_uses_final_fallback_authority() {
    local_fallback_fixture::round4_history_admission(|args, registry, store, reason| async move {
        run_workflow_with_registry(
            &args,
            Some(LocalWorkflowRegistryOverride {
                registry,
                store,
                history_reservation_error: Some(reason),
                cancellation: None,
                events: None,
            }),
        )
        .await
        .map_err(|error| error.to_string())
    })
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn round5_persisted_attempt_telemetry_parity() {
    local_fallback_fixture::round5_persisted_attempt_telemetry_parity(
        |args, registry, store| async move {
            run_workflow_with_registry(
                &args,
                Some(LocalWorkflowRegistryOverride {
                    registry,
                    store,
                    history_reservation_error: None,
                    cancellation: None,
                    events: None,
                }),
            )
            .await
            .map_err(|error| error.to_string())
        },
    )
    .await;
}

#[cfg(test)]
async fn round6_run_harvest_publication(audit_failure: bool) {
    local_fallback_fixture::round6_harvest_publication(
        |args, registry, store| async move {
            run_workflow_with_registry(
                &args,
                Some(LocalWorkflowRegistryOverride {
                    registry,
                    store,
                    history_reservation_error: None,
                    cancellation: None,
                    events: None,
                }),
            )
            .await
            .map_err(|error| error.to_string())
        },
        audit_failure,
    )
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn round6_harvested_body_matches_cli_checkpoint_and_replay() {
    round6_run_harvest_publication(false).await;
}

#[cfg(test)]
#[tokio::test]
async fn round6_audit_failure_leaves_no_successful_checkpoint() {
    round6_run_harvest_publication(true).await;
}

#[cfg(test)]
async fn round7_run_terminal_publication(behavior: &'static str, chain: bool) {
    local_fallback_fixture::round7_terminal_publication(
        |args, registry, store| async move {
            run_workflow_with_registry(
                &args,
                Some(LocalWorkflowRegistryOverride {
                    registry,
                    store,
                    history_reservation_error: None,
                    cancellation: None,
                    events: None,
                }),
            )
            .await
            .map_err(|error| error.to_string())
        },
        behavior,
        chain,
        local_fallback_fixture::TerminalPublicationShape::Single,
    )
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn single_missing_v1_preserves_node_success() {
    round8_run_terminal_publication(
        "v1-missing",
        local_fallback_fixture::TerminalPublicationShape::Single,
    )
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn round7_v1_valid_evidence_publication_matches_cli() {
    round7_run_terminal_publication("v1-final", true).await;
}

#[cfg(test)]
#[tokio::test]
async fn round7_legacy_publication_matches_cli() {
    round7_run_terminal_publication("final-only", true).await;
}

#[cfg(test)]
#[tokio::test]
async fn round7_v1_missing_evidence_without_chain_is_unchanged() {
    round7_run_terminal_publication("v1-missing", false).await;
}

#[cfg(test)]
async fn round8_run_terminal_publication(
    behavior: &'static str,
    shape: local_fallback_fixture::TerminalPublicationShape,
) {
    let mut projections = Vec::new();
    for chain in [false, true] {
        projections.push(
            local_fallback_fixture::round7_terminal_publication(
                |args, registry, store| async move {
                    let events = LocalWorkflowEvents::default();
                    let result = run_workflow_with_registry(
                        &args,
                        Some(LocalWorkflowRegistryOverride {
                            registry,
                            store,
                            history_reservation_error: None,
                            cancellation: None,
                            events: Some(events.clone()),
                        }),
                    )
                    .await
                    .map_err(|error| error.to_string());
                    assert_local_node_completion(
                        &events,
                        true,
                        behavior.starts_with("v1-").then_some(7),
                    );
                    result
                },
                behavior,
                chain,
                shape,
            )
            .await,
        );
    }
    assert_eq!(projections[0], projections[1], "{behavior}");
}

#[cfg(test)]
#[tokio::test]
async fn two_turn_missing_v1_matches_ordinary() {
    round8_run_terminal_publication(
        "v1-missing",
        local_fallback_fixture::TerminalPublicationShape::Predecessor,
    )
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn round8_two_node_v1_valid_matches_ordinary() {
    round8_run_terminal_publication(
        "v1-final",
        local_fallback_fixture::TerminalPublicationShape::Predecessor,
    )
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn round8_two_node_legacy_matches_ordinary() {
    round8_run_terminal_publication(
        "final-only",
        local_fallback_fixture::TerminalPublicationShape::Predecessor,
    )
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn round8_candidate_before_later_turn_matches_ordinary() {
    round8_run_terminal_publication(
        "v1-missing",
        local_fallback_fixture::TerminalPublicationShape::Successor,
    )
    .await;
}

#[cfg(test)]
async fn run_seam_publication_exit(case: &'static str) {
    local_fallback_fixture::seam_publication_exits(
        |args, registry, store, cancellation| async move {
            let events = LocalWorkflowEvents::default();
            let result = run_workflow_with_registry(
                &args,
                Some(LocalWorkflowRegistryOverride {
                    registry,
                    store,
                    history_reservation_error: None,
                    cancellation: Some(cancellation),
                    events: Some(events.clone()),
                }),
            )
            .await
            .map_err(|error| error.to_string());
            assert_local_node_completion(
                &events,
                !matches!(case, "own-audit" | "own-transaction"),
                Some(7),
            );
            if matches!(case, "audit" | "own-audit") {
                assert!(events
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|e| matches!(e, Err(BridgeError::HarvestAuditPersistFailed { .. }))));
            } else if case == "own-transaction" {
                assert!(events
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|e| matches!(e, Err(BridgeError::StoreFailure))));
            }
            result
        },
        case,
    )
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn later_setup_failure_preserves_completed_candidate() {
    run_seam_publication_exit("setup").await;
}
#[cfg(test)]
#[tokio::test]
async fn later_executor_error_preserves_completed_candidate() {
    run_seam_publication_exit("audit").await;
}
#[cfg(test)]
#[tokio::test]
async fn later_cancellation_preserves_completed_candidate() {
    run_seam_publication_exit("cancel-before").await;
    run_seam_publication_exit("cancel-running").await;
}
#[cfg(test)]
#[tokio::test]
async fn dependent_observes_committed_candidate() {
    run_seam_publication_exit("observe").await;
}
#[cfg(test)]
#[tokio::test]
async fn own_publication_failure_blocks_dependents() {
    run_seam_publication_exit("own-audit").await;
    run_seam_publication_exit("own-transaction").await;
}

#[cfg(test)]
fn assert_local_node_completion(events: &LocalWorkflowEvents, published: bool, used: Option<u64>) {
    let events = events.lock().unwrap();
    let completions: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Ok(bridge_workflow::executor::WorkflowEvent::NodeFinished {
                node,
                ok: true,
                output,
                usage,
                ..
            }) if node.as_str() == "node" => Some((output, usage)),
            _ => None,
        })
        .collect();
    assert_eq!(completions.len(), usize::from(published));
    if published {
        assert_eq!(completions[0].0, "answer");
        assert_eq!(completions[0].1.as_ref().and_then(|usage| usage.used), used);
    }
}
