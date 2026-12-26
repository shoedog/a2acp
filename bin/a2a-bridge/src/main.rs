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
mod cmd;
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
use cmd::containers::*;
use cmd::implement::*;
use cmd::init::*;
#[cfg(test)]
use cmd::serve::open_serve_history_stores;
use cmd::session::*;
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
#[path = "main_governed_startup_tests.rs"]
mod governed_startup_tests;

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
        TopSubcommand::Serve => return cmd::serve::serve_cmd(&raw_args).await,
        // An unknown first token must NOT silently serve (a typo'd subcommand or flag
        // would otherwise be swallowed and the default served).
        TopSubcommand::Unknown(other) => {
            return Err(format!(
                "a2a-bridge: unknown subcommand {other:?} (expected: serve | mcp | run-workflow | usage | run-batch | batch | models | compatibility | smoke | fallback-plan | implement | merge | containers | storage | workflow-stats | submit | task | task-spec | provider-effect-key | provider-refresh | prompt | session | init | validate | doctor | help)"
            )
            .into());
        }
    }
}

#[cfg(test)]
#[path = "main_cli_tests.rs"]
mod cli_tests;

#[cfg(test)]
#[path = "main_fallback_tests.rs"]
mod main_fallback_tests;
