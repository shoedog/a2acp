# Onboarding — running the a2a-bridge with your own agents

> **Agent/operator preflight:** use the
> [`a2a-bridge-operator` skill](../skills/a2a-bridge-operator/SKILL.md) and check the current
> [`compatibility matrix`](compatibility.md) before spending a live agent turn. Use
> [Compatibility and dogfooding routing](compatibility-routing.md) before selecting a provider, model,
> effort, or independent review lens.

The bridge is an A2A↔ACP server: it fronts one or more agent CLIs (kiro, codex,
claude) — or an OpenAI-compatible HTTP backend — behind the A2A protocol, and can
run multi-agent **review workflows**. This guide gets an external project from zero
to a running multi-agent bridge.

> **Just want to run a design/review/implement against another repo (e.g. from an agent)?**
> See [`AGENTS.md`](../AGENTS.md) for the copy-paste quickstart, and `a2a-bridge help` /
> `a2a-bridge <subcommand> --help` for flags. You do not need to read the source.
>
> **Running several in parallel?** Concurrent containerized runs are **safe with one shared config** — same
> repo twice, or different repos at once. Each run stamps a unique `a2a.run` instance id (`{pid}-{nonce}`)
> into its container names (no name clash) and holds an OS `flock` lease that marks it alive, so a peer's
> before-first-use recovery classifies + reaps only **crashed** (Dead) orphans, never a live run's containers
> (ADR-0025). Concurrent execution is only half of a parallel implementation flight; use the ownership and
> integration protocol in [ADR-0040](adr/0040-parallel-implementor-flight.md). Inspect or clean up with
> `a2a-bridge containers list|reap`.

> **Podman (macOS):** use `examples/a2a-bridge.containerized.podman.toml` and see
> `docs/containerized-agents.md` → §9 Podman (separate image store, `podman-egress.sh`, re-up after a
> `podman machine` restart, kiro re-mint). Docker stays the default.

## Billing identities

`[[billing_identities]]` maps an exact agent ID and dispatched model selector to an
operator-owned account group and billing mode:

```toml
[[billing_identities]]
agent = "claude"
model = "opus"
account_group = "engineering"
billing_mode = "subscription" # or "metered"
```

The selector is the exact configured model, override, or fallback candidate recorded as
`attribution.effective_model`. Adapter-internal alias resolution (such as `opus` to `default`)
does not change the billing key. Operators map the spellings they dispatch; an absent selector
or missing exact mapping stays unmapped. Billing adds no inference, probing, or relabeling.
Serve reloads validated mappings with the registry generation. Each attempt freezes its identity
at start; invalid reloads retain both the previous registry and its mappings.

## Quick start

```sh
# Scaffold a working multi-agent config + the review prompts into your project.
a2a-bridge init --dir .            # default agents (kiro, codex, claude, api)
# or a subset:
a2a-bridge init --dir . --agents kiro,codex

# Run it (the config's dir is the base for prompt + relative store paths).
a2a-bridge serve --config ./a2a-bridge.toml
```

`init` writes `a2a-bridge.toml`, `prompts/*.md`, `README-a2a-bridge.md`, and a
`.a2a-bridge/` store dir. It refuses to overwrite existing files unless `--force`
(and only ever touches those managed files).

Bare `a2a-bridge` (no subcommand) also serves, but reads `./a2a-bridge.toml` from
the CWD and now **errors** (with an `init` hint) if that file is absent — `init`
is the only thing that writes a config, so there's no more silent single-agent
default to be surprised by. Use `init` + `serve --config` for multi-agent. An
unknown subcommand or flag also errors instead of silently serving the default.

## Agent config reference

Each `[[agents]]` entry is one backend:

- **`kind = "acp"` (default):** a process spoken to over ACP. Requires `cmd`
  (+ optional `args`). Every ACP `cmd` must appear in `[registry] allowed_cmds`
  (an exact allowlist — renamed wrappers or absolute paths must match).
- **`kind = "api"`:** an OpenAI-compatible HTTP backend. Requires `base_url` and
  `api_key_env` (the **name** of an env var holding the token — never the secret).
  No `cmd`, not in `allowed_cmds`.

| agent  | `cmd`              | auth                          |
|--------|--------------------|-------------------------------|
| kiro   | `kiro-cli` `["acp"]` | `kiro-cli login` if needed |
| antigravity | `agy` `["acp"]` | Sign in with `agy`, then use `pre_authenticated = true` |
| codex  | `codex-acp`        | `codex login` + `pre_authenticated = true` |
| claude | `claude-agent-acp` | claude subscription / login   |
| opencode | `opencode` `["acp"]` | OpenCode/provider credential + `pre_authenticated = true` |
| api    | —                  | `OPENAI_API_KEY` (env var name) |

Set `pre_authenticated = true` when an ACP process already has credentials from its host profile or a
mounted auth file. This prevents the bridge from invoking an advertised interactive login method during
startup. Do not combine it with `auth_method`, which explicitly asks the bridge to authenticate.

#### Google Antigravity

Install the [Antigravity CLI with ACP](https://antigravity.google/docs/cli/acp/).
Check `agy acp --help` and sign in interactively with `agy` under the same OS account
that will run the bridge. The bridge launches the CLI over stdio and reuses its host
profile, tools and settings. No Python SDK is needed. Use trusted workspaces.

In a fresh directory, run the following checks before starting the server.

```sh
a2a-bridge init --agents antigravity
a2a-bridge validate --config a2a-bridge.toml
a2a-bridge doctor --config a2a-bridge.toml --json
a2a-bridge models --config a2a-bridge.toml --agent antigravity --json
```

For an existing config, add `agy` to the registry's explicit `allowed_cmds` list
and append this entry. Keep any other agents and your current default.

```toml
[[agents]]
id = "antigravity"
cmd = "agy"
args = ["acp"]
pre_authenticated = true
```

Use that config with `serve`, local CLI workflows or an external controller's
`mcp` process. Ensure the launching process can find `agy` on its PATH.
Leave model, effort and mode unset for CLI defaults. For overrides, use values
advertised by the local catalog. Discovery alone does not verify a prompt.

#### Codex session titles

Set `rename_new_sessions = true` on a `cmd = "codex-acp"` entry (host, `:ro` reader or `container_rw`)
to stop the codex adapter from starting its title-generation thread. Left alone, the adapter starts a
second codex thread after a new session's first turn, spends one model turn on it to generate a title,
and never lets it go; that thread starts every process-backed MCP server in codex's own config, and the
bridge has no id to close it with, so those processes live until the adapter exits. With the option on, the bridge names each newly minted agent session once before it serves a turn: it uses ACP `session/set_title` when the adapter advertises `sessionCapabilities.title`, and falls back to the adapter's `/rename <name>` slash command otherwise (one attempt; a rejected `session/set_title` never falls back to `/rename`). Title-thread suppression was measured on `/rename` (see the compatibility note below); verify native `session/set_title` suppression on a new adapter version before relying on it. The name is the bridge session key with every character outside `[A-Za-z0-9._:@-]`
replaced by `_`, cut to 96 characters; the thread appears under that name in codex's own session list.
The rename is best-effort, a single attempt bounded at 5 s: one that is refused, unanswered or cut off
is traced (`acp.session_rename_*`) and the same session is served as it is. A rename still unanswered
at 5 s is not waited on or cancelled, so output the adapter sends late for it can reach the session's
first turn; the tested adapter versions answer `/rename` in well under a second. The field defaults
false and is rejected for any other `cmd`, including a wrapper script that launches `codex-acp` under
another file name, because another adapter would hand the text to its model as a prompt. It is tied to
the adapter versions it was measured on; read the
[compatibility note](compatibility.md#codex-acp-title-generation-thread-and-rename_new_sessions--2026-10-13)
before enabling it on a different version. Model-catalog probes never rename.

Set `host_fallback_eligible = true` only on an unsandboxed `kind = "acp"` entry that may be selected by
the local `fallback-plan` command for trusted own-repo read-only verification. The field defaults false,
does not infer trust, and does not execute or authorize an in-process fallback. API, sandboxed ACP, and
`container_rw` entries reject the field when true.

Planning that distinct verification requires `--trusted-session-cwd <exact-owned-repo>`. The path must be
an existing canonical directory, must exactly match the failed smoke's reported cwd as evidence, and must
remain under the current source agent's canonical read-only mount. Only that exact path enters the emitted
argv. The exact repo and source-mount objects each carry a plan-time canonical path plus a
descriptor-derived persistent-object fingerprint in the closed action guard. A guarded host smoke
revalidates both exact directory objects plus the source/target/config/executable guard before spawn; a
same-mount symlink/sibling, source-mount symlink retarget, or inode-reuse replacement fails closed.
Guarded composition ignores target `session_cwd`/`cwd` aliases and uses the pinned object-addressed cwd
for native MCP/Kiro inputs, process redaction, and ACP session configuration. Filesystems without a
durable object ID/handle cannot emit an eligible plan. It does not invoke the degraded container runtime
for recovery or run-end cleanup and records that backstop as `not_needed`.

This onboarding page is a stable behavior/setup surface, not the current release-status cursor. Current
slice, review, and gate state is owned by
[`reliability-execution-roadmap.md`](reliability-execution-roadmap.md).

### model / effort / mode

All three are OPTIONAL and applied per session. Model and effort are
**capability-driven**: at session start the bridge reads the config options the
agent advertises, then sets the requested value via `session/set_config_option`.

**Discover the valid values without guessing.** `a2a-bridge models [--config <f>]
[--agent <id>] [--match <substring>]... [--json]` probes each configured agent live and prints its
advertised models (+ effort levels + modes), so you know exactly what to put in a
config or a per-request override. The same matrix rides the Agent Card as the
`agent-models` extension (`capabilities.extensions[].params.agents`), probed at
`serve` startup and refreshed on `SIGHUP` — a remote A2A orchestrator can read it
to pick a valid override with no out-of-band knowledge. Use `a2a-bridge.model`
only when that agent's catalog entry has `model_configurable: true`; Kiro's
native model list is currently discovery-only under ACP SDK 1.x.

| knob     | how it's applied                              | caveat |
|----------|-----------------------------------------------|--------|
| `model`  | `session/set_config_option` (model) | **VALIDATED at mint** — pinning a value the agent does not advertise hard-fails the session (the error lists the advertised values). claude and codex advertise model ids via `session/set_config_option(category="model")`; agents whose catalog entry has `model_configurable: false` must be left unpinned. Raw advertised ids win; if `opus` is not advertised it falls back to `default`. Fable-family model ids are blocked by this bridge and omitted from the usable model catalog. claude's served model shows in claude's own transcript, not the bridge's. |
| `effort` | `session/set_config_option` (thought-level)   | Applied to **any** agent that advertises one (codex `reasoning_effort`, claude `effort`). Falls back to the highest supported level **≤** requested; skipped with a warn if the agent advertises none. Values: minimal/low/medium/high/xhigh/max |
| `mode`   | `session/set_mode`                            | **HARD-fails** on an unknown/invalid mode id — set only to a mode your agent advertises (the reference config omits it) |
| api      | only `model` is applied                       | `effort`/`mode` are ignored for `kind="api"` |

### OpenCode ACP: keep the provider in the model ID

OpenCode is one ACP process (`cmd = "opencode"`, `args = ["acp"]`) that can route to several model
providers. Changing the model prefix changes the provider *inside OpenCode*; it does not change the bridge
agent kind. In particular, OpenCode Go is not Ollama and is not OpenRouter:

| intended route | bridge agent kind | exact model shape | prerequisite |
|---|---|---|---|
| OpenCode Go subscription through OpenCode | `acp` | `opencode-go/<model>`, for example `opencode-go/gpt-5.6-luna` | OpenCode Go access; `OPENCODE_API_KEY` visible to the bridge process |
| free OpenRouter routing through OpenCode | `acp` | `openrouter/openrouter/free` | `OPENROUTER_API_KEY`; owner policy permits free models only |
| local Ollama through OpenCode | `acp` | `ollama/<configured-model-id>` | a running Ollama server plus an explicit `provider.ollama` block in `opencode.json` |
| OpenRouter directly through the bridge | `api` | `openrouter/free` | `base_url = "https://openrouter.ai/api/v1"`; no `opencode` process |
| local Ollama directly through the bridge | `api` | the server model ID, for example `qwen3.5:9b` | `base_url = "http://localhost:11434/v1"`; no `opencode` process |

The doubled `openrouter` in `openrouter/openrouter/free` is intentional: the first component is OpenCode's
provider ID and the remaining `openrouter/free` is OpenRouter's model ID. Conversely, a direct bridge
`kind = "api"` entry sends only `openrouter/free` to OpenRouter. Do not put `ollama/...` or
`openrouter/...` in an OpenCode Go entry; use the literal `opencode-go/...` prefix.

Use [`examples/a2a-bridge.opencode-go.toml`](../examples/a2a-bridge.opencode-go.toml) as the minimal
copyable OpenCode Go config. `pre_authenticated = true` prevents the bridge from invoking OpenCode's
interactive login method; it does not create credentials. The environment or OpenCode's credential store must
already make the selected provider available.

Discover provider-qualified IDs before pinning one:

```sh
opencode auth list
opencode models opencode-go --refresh
opencode models openrouter
opencode models ollama

a2a-bridge validate --config examples/a2a-bridge.opencode-go.toml
a2a-bridge models --config examples/a2a-bridge.opencode-go.toml --agent opencode-go
```

The `models` commands list catalogs and send no model prompt. `opencode models <provider>` filters OpenCode's
catalog by provider. In contrast, `a2a-bridge models --agent opencode-go` filters by bridge agent ID, so that ACP
probe reports OpenCode's combined multi-provider catalog and intentionally does not apply the configured model.
Require `model_configurable: true` and the selected `opencode-go/...` ID to be present; the probe's `current`
field is OpenCode's discovery-session default, not evidence that the configured pin was ignored. Catalog
membership is not live-inference proof.
On 2026-09-04, OpenCode 1.18.27 exposed 27 active OpenCode Go IDs on this operator; the current command output,
not this dated snapshot, is authoritative:

```text
deepseek-v4-flash                 deepseek-v4-flash-vision-exp
deepseek-v4-pro                   glm-5.1
glm-5.2                           glm-5.3
glm-5.3-flash                     gpt-5.6-luna
grok-4.6                          hy3
hy4-preview                       kimi-k2.6
kimi-k2.7-code                    kimi-k3
longcat-2.0                       mimo-v2.5
mimo-v2.5-pro                     minimax-m2.7
minimax-m3                        muse-spark-1.2-contributor
muse-spark-1.3-contributor        omen-alpha
qwen3.6-plus                      qwen3.7-max
qwen3.7-plus                      qwen3.8-flash
qwen3.8-max
```

Operator policy allows any exact model currently returned under `opencode-go` by the subscribed plan. OpenRouter
remains free-only: prefer `openrouter/openrouter/free`, or independently recheck zero pricing and tool support
before selecting a concrete `:free` model. Local Ollama is configuration-defined rather than automatically
available. Follow the [official OpenCode provider guide](https://opencode.ai/docs/providers/) for its required
`provider.ollama` block and verify the exact ID with `opencode models ollama`.

### Turn liveness: `[agents.liveness]`

Every ACP turn outside a workflow runs under two bounds:

- **Silence cutoff, default 30 minutes.** The turn ends with `acp.prompt.silence_cutoff` when the agent
  shows no activity for that long while no tool call is open and no permission request is pending.
  Activity is any `session/update` (message, thought chunk even with empty text, plan, tool call or
  update, any other variant) except a usage update whose totals and cost repeat the previous one's,
  plus the arrival or the resolution of a permission request. A tool call whose status is `pending` or
  `in_progress`, or a pending permission request, pauses the clock until it closes, so a long
  `cargo test` never trips it.
- **Turn work cutoff, default 2 hours.** The turn ends with `acp.prompt.work_cutoff` after that long,
  whatever is open: it is the backstop for a hung tool. A watched unary turn (below) has none by
  default: its client sees the heartbeat and can cancel.

```toml
[[agents]]
id = "codex"
cmd = "codex-acp"

[agents.liveness]
silence_cutoff_secs = 2700   # 45 minutes
work_cutoff_secs = 0         # off
```

Values are whole seconds, at most 2592000 (30 days); `0` turns that bound off and an absent field keeps
the default. Both endings are fatal `Timeout` failures that are never retried: the bridge sends
`session/cancel`, waits `cancel_grace`, then terminates the agent process, so the
[watchdog's blast radius](containerized-agents.md#e9-watchdog-agentswatchdog--blast-radius-on-shared-backends)
applies to a shared process-backed agent too. The table is part of the agent's frozen provider-effect
identity, automatic workflow admission accepts it (unlike `[agents.watchdog]`), and `container_rw` agents
apply it inside the container. Workflow node turns follow the next section. `[agents.watchdog]` keeps
working unchanged alongside; bounds due at the same instant are reported as watchdog, then work cutoff,
then silence.

### Workflow node turns: `[[workflows]] silence_cutoff`

A workflow freezes its silence cutoff when the run is admitted (local `run-workflow`, and served,
detached, batch and resumed workflows). Every node turn, preflight included, then runs under it: by
default the node agent's `[agents.liveness] silence_cutoff_secs`, else 30 minutes. A node that trips it
ends `TimedOut` with `acp.prompt.silence_cutoff` and is never retried, even with `retry`, since the
agent may have accepted the prompt. Node turns carry no turn work cutoff: the workflow's own 2-hour
work cutoff stays their backstop and is unchanged.

```toml
[[workflows]]
id = "code-review"
silence_cutoff = 2700     # 45 minutes; or "off"
```

```sh
a2a-bridge run-workflow code-review --input task.md --silence-cutoff 900   # or: --silence-cutoff off
```

Values are whole seconds, at most 2592000 (30 days); `"off"` (or `0`) means no silence cutoff. The flag
beats the workflow's value, which beats the agent default, and an explicit off at either level stays off
rather than falling back to the default. `--silence-cutoff` is refused with `--serve`: a served workflow
takes its value from the server's config. Runs admitted before this setting existed keep no silence
cutoff when resumed, and the `implement` review-the-diff workflow, which runs without frozen controls,
keeps none either.

### Watching a run: the heartbeat and per-request bounds

`submit` and `run-workflow` (local and `--serve`) print one stderr line per beat while the run is in
flight, first after 60 s and then every 60 s; stdout carries only the usual output:

```text
[heartbeat] elapsed=14m00s turns=1 agent=codex last_activity=2m10s open_tool="cargo test" tool_kind=execute tool_age=9m02s silence=paused cutoff=30m
[heartbeat] elapsed=15m00s liveness=unavailable
```

Each in-flight turn is listed with its agent, the time since its last activity, its oldest open tool
call, whether its silence clock is paused, its silence `cutoff` and any `work_cutoff`; `turns=0` means
none is in flight right now (for example between workflow nodes). `--serve` adds `last_frame=`, the age
of the last SSE frame. Tool titles and kinds come from the agent and are escaped, so a beat is always one
line. `liveness=unavailable` means the poll got no answer in time (`min(10 s, interval / 2)`) or the
server predates the bridge-private `TaskLiveness` method; the next beat polls again.

| Control | Effect |
|---|---|
| `--heartbeat-secs <n>` | beat every `n` seconds; `0` is off |
| `--no-heartbeat` | no heartbeat |
| `A2A_BRIDGE_HEARTBEAT_SECS=<n>` | the interval when neither flag is given; a flag beats it |

While its heartbeat is on, `submit` marks its unary turn as watched
(`a2a-bridge.client_watching=true`): the turn dies with the client (closing the connection cancels the
ACP prompt) and has no default 2-hour work cutoff. Scripts that want the backstop pass `--no-heartbeat`.

Any served `message/send` or `message/stream` request can set its turn's bounds in `message.metadata`.
Each value must be a JSON string: a native number (`0` included), boolean, null, array or object is
refused as `InvalidRequest`, as is a string that is not one of the values below:

| Key | Values |
|---|---|
| `a2a-bridge.silence_cutoff_secs` | `"off"`, `"0"` or whole seconds up to `"2592000"`; beats `[agents.liveness]` |
| `a2a-bridge.work_cutoff_secs` | same; beats `[agents.liveness]` |
| `a2a-bridge.client_watching` | `"true"` or `"false"`; honoured on unary `message/send` only |

A `fan-out` request applies them to its local leg, which `TaskLiveness` reports under the task id; the
peer leg is unaffected. As for a single-agent turn, only unary `message/send` honours `client_watching`:
dropping that request drops the local leg, which cancels its ACP prompt. A streaming fan-out ignores it.
Served workflows ignore all three: their node turns follow the frozen workflow policy above and keep the
workflow's 2-hour cutoff, whatever the client asked.

### Warm turn setup and cancellation

After an adapter replies to `session/new`, ordinary ACP mode, model and effort configuration
share a 60-second deadline. A stall returns `acp.config.timeout` before the prompt is sent.
A disconnect during a fresh checkout releases its configuration claim. `CancelTask` on a
running warm turn uses its context, generation and operation to reach the owning agent,
including when another agent is the default.

### Changing a model on a warm context

Send the next turn to the same agent and context with a new model, effort, or both.
For example, with an idle context named `review` and a model advertised by its agent:

```sh
a2a-bridge submit --context review --agent codex --model "$MODEL" --effort high --input followup.md
```

Keep the same working directory and mode. A2A uses the message metadata keys
`a2a-bridge.model` and `a2a-bridge.effort`. In an MCP connection, pass `model` and
`effort` alongside `context` and `input` to `continue`. Omitted selections inherit the
context's last confirmed values. A successful switch reuses the session, including its
history and tool state. Concurrent checkouts see a busy context during the change.

Host ACP relies on the live session's configuration options and their returned current
values, or on a successful legacy `session/set_model` acknowledgement where applicable.
The legacy acknowledgement provides no independent readback. A catalog listing alone
does not prove live switching support. A rejected, unconfirmed or timed-out change can
expire the session. If reseeding is required, start a new context with the history you need.

To declare an automatic switch, list the target in the agent's `fallback_models`
and add a chain. Replace the example identifiers with exact advertised model IDs.

```toml
# In the existing [[agents]] entry for "reviewer"
model = "model-a"
fallback_models = ["model-b"]

[[routing.chains]]
id = "reviewer-capacity"
source = { agent = "reviewer", model = "model-a" }
causes = ["quota_exhausted"]
steps = [{ agent = "reviewer", model = "model-b" }]
```

For a retained direct turn, a declared fallback chain can advance to another model of
the **same agent** only after a matching typed prompt rejection before a stream opens.
The bridge requires affirmative non-acceptance, no observed effects, a drained turn on
the original session, unchanged authority and a confirmed model change. Each candidate
gets its own usage record. Failed prompts can retain pending actuals. Once a stream
opens, even a quota error cannot trigger replay. Ordinary ACP prompt RPC errors after
dispatch are therefore ineligible. The automatic path requires accounting and durable
history and excludes installed budget policies, forks, pending seed or injected input,
and adapters without a live cleanup check. It never migrates the conversation.

### Handing work to a different provider

Use a matching CLI and server with handoff support. An older server can ignore unfamiliar metadata.
For example, configure two local ACP agents, `go-source` and `go-target`, with the same OpenCode
launcher, arguments and permissions, but different provider/model defaults. Start the conversation
on the source, then inspect the export before choosing whether to send it.

```bash
a2a-bridge submit --agent go-source --context design-a --input brief.md
a2a-bridge session handoff-preview design-a
a2a-bridge submit --handoff-from design-a --agent go-target --context design-b --input next.md
```

The preview (`SessionHandoffPreview` with `contextId`) returns the proposed seed. Keep it private.
User text, assistant replies, paths and tool previews may contain secrets. Preview and submission
take independent snapshots, so keep the source idle between them. A shared server identity counts
as one caller. Use a trusted server and send history only to providers allowed to see it.

The next request starts a separate, independently accounted warm session. Its first part contains
a short extractive note and the recorded transcript. The final part is your new instruction.
The note quotes the first request, explicit decisions, latest answer and next steps when available.
It requires no summary prompt. Check it for omissions. The source stays usable. No live tools,
permissions, hidden reasoning, raw provider envelopes or full tool outputs move across.
Only the current generation is captured in memory. Clear, compaction, expiry, release or restart
can discard that history. An export over 128 KiB or 2,048 recorded events is refused.

For unary or streaming sends, set `message.metadata["a2a-bridge.handoff_from"]`, an explicit
`a2a-bridge.agent` and an unused `message.contextId`. You can also specify `a2a-bridge.model`.
On `a2a-bridge mcp`, call `handoff_preview` with `context` to inspect the seed and `run` with
`handoff_from`, an explicit unused `context`, and an explicit compatible `agent` (plus optional
`model`/`effort`). All tool calls on one `a2a-bridge mcp` process share one dedicated MCP caller
identity isolated from A2A callers; `handoff_from` is refused under an installed budget policy.
The source must be idle, owned by the same caller and free of pending injections or seeds.
The target inherits its working directory. Launcher, sandbox and mounts, configured directories,
mode, MCP configuration and authentication posture must match. Different launchers such as
Claude Code and Codex are ineligible. Direct API routes, extensions, forks, skills, workflows,
fan-out, budget-governed turns and automatic fallback are outside this path.

### Forking a warm context: `a2a-bridge.fork_from`

Build one warm conversation once, then branch it into many independent ones that each start with the same
history. A served `message/send` (unary or streaming) may carry the bridge-private metadata key
`a2a-bridge.fork_from`, set to the id of an existing, idle warm context:

```sh
a2a-bridge submit --input packet.md --context packet                       # build the shared prefix once
a2a-bridge submit --input claim-1.md --fork-from packet --context claim-1  # branch it, once per claim
a2a-bridge submit --input claim-2.md --fork-from packet                    # the server allocates the id
```

- `message.contextId` names the **new** context, which must be unused; omit it and the bridge allocates one and
  returns it (`task.contextId` in the unary reply, the SSE frames' context on a streaming one, and a
  `context_id=` line from `submit`). The message runs as the first turn of the new context, on a fresh agent
  session the bridge forks from the source's with ACP `session/fork`.
- The new context runs the source's agent: a fork that names neither `a2a-bridge.agent` nor a skill takes its
  source's agent rather than the registry default, and one that names a different agent is refused as a
  `ConfigMismatch` on `agent`, as for any warm context. It records the source's effective config, with the
  message's own `a2a-bridge.model`,
  `effort`, `mode` and `cwd` layered on top as for any first turn. A fork's `cwd` must pass the same
  `allowed_cwd_root` check as any request.
- The source is only read. It stays usable, keeps its history, and is not consumed; later turns on the source or
  on any fork never change the other's history. A source may have many forks, taking turns concurrently within
  the agent's usual limits. Each fork is a context of its own: it is accounted like any other turn (usage rows,
  attribution, heartbeat and liveness), and it expires (idle TTL), is released and is cancelled independently of
  the source and of its siblings.
- Each refusal happens before any provider prompt work, leaves the source untouched, and is a JSON-RPC
  `-32600` error whose `error.data.reason` is stable (on a streaming request that has already opened its SSE
  response, the same code is the `reason` field of the `error` frame):

  | `reason` | when |
  |----------|------|
  | `fork_source_not_found` | the source context is unknown or was released |
  | `fork_source_expired` | the source expired, is being torn down, or its agent was reloaded since its first turn |
  | `fork_source_busy` | the source has a turn or another operation in flight (fork only an idle context) |
  | `fork_source_not_started` | the source has no agent session yet (it took no turn since it was created, compacted or reset) |
  | `fork_target_in_use` | the new context id is already a live context |
  | `fork_adapter_unsupported` | the agent's adapter did not advertise `session/fork` at `initialize` |
  | `fork_backend_unsupported` | the backend kind cannot fork: API agents, `container_rw` implement sessions, containerized readers (refused for now), workflows, fan-out and delegation |
  | `fork_cwd_outside_root` | the `a2a-bridge.cwd` override lies outside `allowed_cwd_root` |
  | `fork_agent_mismatch` | the request names an `a2a-bridge.agent` other than the one the source runs on (omit the key to inherit the source's agent) |
  | `fork_timeout` | once the fork's turn in the per-source fork queue came (forks of one source copy one at a time; waiting behind siblings does not count), the adapter's `session/fork` answer and the new context's mode/model/effort configuration did not finish within 60 s, so a stalled adapter holds the source and the queue for at most one deadline per fork; the new context is removed and its id is reusable; an agent session the adapter already returned is released with it (closed with `session/close` when the adapter advertises it, otherwise dropped) |

- A fork copies the source's agent-side history only: input queued for the source's next turn (`inject`, a
  compaction seed) is not carried. A fork does not refresh the source's idle clock, so a long batch of forks
  from one source should keep it warm with its own turns or a larger `warm_idle_ttl_secs`; a source that
  expires mid-batch refuses later forks with `fork_source_not_found`.
- A source that is released and recreated under the same id while a fork is being admitted or copied is
  detected, including in the window before the agent is resolved: the fork is discarded with
  `fork_source_expired` rather than carrying the replacement's history.
- Fork setup is owned by the bridge, not the request: a client that disconnects mid-setup leaves no half-made
  context behind. The new context and its agent session are released, and its id is free to use again.
- `[worktrees]` agents and containerized agents do not fork; their catalog entries carry no `fork` key.
- **Discover support first.** `a2a-bridge models --json` (and the Agent Card's `agent-models` extension) carries
  `"fork": true` for a host agent whose adapter advertised `session/fork`; the key is absent otherwise.
  claude-agent-acp 0.119.2, codex-acp 2.17.0, OpenCode 1.19.6 and Antigravity (`agy`) 1.6.2 advertise it.
- The key names a local session, so it is never forwarded: delegation sends no request metadata to a peer, and a
  request that would route to a peer is refused (`fork_backend_unsupported`) before anything is sent.
- On `a2a-bridge mcp`, pass `fork_from` to `run` with an optional unused `context` (allocated and
  returned in `context` when omitted), optional `agent` (inherits the source's agent when omitted),
  and optional `model`/`effort`/`mode`/`cwd` overrides layered on top of the source's config.
  Refusals return `isError: true` with `"fork refused: <reason>"` using the same stable codes above.
- Not covered: forking inside a workflow node, and lineage across a bridge restart beyond what
  context persistence already keeps.

### Workflow node selections

Each `[[workflows.nodes]]` may set optional `model`, `effort`, and `mode` fields.
Each present field overrides that agent's default independently; omitted fields inherit it.
For example, two nodes can share `agent = "opencode"` while selecting different raw advertised
model IDs. Served workflow requests cannot override these selections with request metadata.
ACP and `container_rw` entries use their existing capability checks; `api` entries support only
`model` and reject node `effort`/`mode` during configuration validation. Invalid effort names fail
parsing. Unadvertised ACP models, invalid modes, and blocked Fable selections fail through the
normal session configuration gates before the task prompt. The Fable authorization switch still
applies, and enabling it does not bypass advertised-capability checks. Effort retains the existing
supported-level fallback behavior.

Node-start progress and the replayable journal carry the effective configured selection, which is
configuration intent rather than confirmation of the provider's applied identity. Frozen admission
and resume retain the same node selections. Use repeatable `models --match <substring>` filters to
narrow advertised model IDs (case-insensitive OR), for example `models --agent opencode --match
opencode-go/ --json`. Filters preserve other capability fields, failure records and exit status;
no matches produce an empty model list for an available agent.

### Workflow preflight and fallback models

`preflight = true` is optional and defaults off. When enabled on an agent entry, each workflow run sends one fixed smoke prompt before the first real node turn for each distinct effective model/effort/mode selection: `Reply with exactly PONG and nothing else.` The bridge may try the next configured `fallback_models` entry only after resolution/configuration fails before prompt dispatch, or after prompt-open returns typed proof that the prompt was not accepted. Once prompt-open succeeds, an empty, non-`PONG`, cancelled, broken-stream, or cleanup-failed result is sticky for the run and is never replayed. The first model that replies exactly `PONG` is used for real workflow turns sharing that selection in the run; effort, mode, cwd, auth, sandbox, and MCP settings are otherwise unchanged.

If every eligible candidate fails, or an accepted/possibly accepted smoke does not succeed, the node fails before the real prompt and the failure names the models attempted up to the acceptance barrier. Leave both keys absent for the previous no-preflight behavior.

**Effort levels are model-dependent.** If you set a level the active model does
not support, the bridge falls back to the highest supported level **at or below**
it (e.g. `xhigh` runs as `high` on Sonnet 4.6 / Opus 4.6). A level *below* the
agent's lowest advertised level is skipped (with a warn), leaving the default.

| model | supported effort levels |
|-------|--------------------------|
| Opus 5.6, Sonnet 5.6, Opus 4.8, Opus 4.7 | low, medium, high, xhigh, max |
| Opus 4.6, Sonnet 4.6        | low, medium, high, max |
| codex (gpt-5.x)             | low, medium, high, xhigh |

Auth failures generally surface on the **first request** to an agent, not at
serve boot.

## Review workflows

The default `code-review` is one `gpt-5.6-sol`/`xhigh` hard-read-only pass. It finishes correctness analysis
before assigning every WRONG/SMELL real-world trigger conditions, likelihood, exposure, repair cost, and a
blocker/defer recommendation. `spec-review` and `plan-review` retain their independent codex + claude lenses and
synthesis. `init` currently emits the review bundle when both agents are scaffolded because those latter workflows
still reference both.

`--input` is a **typed task-spec** (E7): a file (or `-` for stdin) with YAML front-matter
declaring `task-type:` + a markdown body (`## Acceptance Criteria`, …), validated before dispatch.
Run `a2a-bridge task-spec template code-review > task.md` to scaffold one, or
`a2a-bridge task-spec schema` to list the types. (`task-type: freeform` wraps plain prose.)

```sh
# Offline (foreground) — prints the synthesis:
a2a-bridge run-workflow code-review --input task.md --config ./a2a-bridge.toml

# Detached (durable) — returns a task id, then follow live progress over SSE:
a2a-bridge submit code-review --input task.md --url http://127.0.0.1:8080
a2a-bridge task watch <task-id> --url http://127.0.0.1:8080   # reattachable (ADR-0015)
```

### Code-nav tooling (all reviewers)

Reviewers run **read-only** and get a consistent code-nav toolset to verify claims
against the real code, not just the artifact: **prism** structural navigation
(`mcp__prism__nav_*` — wire `[[agents.mcp]]` prism per agent, host-side), and
**git archaeology** (`git blame`, `git log -L`, `git log -S/-G` pickaxe). Every
reviewer is instructed to do a thorough, human-style **line-by-line** read
regardless of size — depth never licenses a shallower read.

### Adaptive depth (the `implement` review-the-diff)

`implement` still resolves light/standard/thorough workflow ids from the committed diff size, but the shipped
containerized default binds all three ids to the same single Sol/xhigh risk-triaged pass. This preserves one
billable reviewer while allowing an operator to configure alternate tier shapes explicitly:

- **light / standard / thorough (shipped default):** one Sol/xhigh reviewer, read-only, with direct
  `VERDICT: APPROVE|REJECT` output and no synthesis turn.
- **custom tiers:** may add slices, independent lenses, or draft/refine passes, but each extra provider turn needs
  explicit cost authorization and a separately declared convergence cap.

Auto-selected from `git diff --numstat` each attempt; override with
`a2a-bridge implement … --depth auto|light|standard|thorough`. A forced depth is
stored in the resume checkpoint (and `--depth` on `--resume` overrides it).

### Clone config guard

Host Git in an implementation clone uses an explicit `.git` directory and worktree, with
`core.fsmonitor=false`. By default, `[implement] clone_config_guard = true` also requires an allowlisted
clone config and pauses the warm writer during host Git. Resume recovers orphans and confirms container
absence before inspecting HEAD; merge confirms absence without reaping. Keep the run's container runtimes
configured and available for these entry checks.

Use `clone_config_extra_keys = ["core.autocrlf"]` under `[implement]` to admit additional exact keys
(case-insensitive; empty keys and subsection wildcard forms are rejected). Setting
`clone_config_guard = false` skips config admission, writer pause custody, and container entry checks,
and prints one warning per invocation: an agent can use the clone's Git config to run commands on the
host. Resume and merge use the setting in the config passed to that command. Explicit repository paths
and `core.fsmonitor=false` remain enabled with the opt-out.

### Custody, evidence, and kept clones

The host backs up implement commits before review and merge. Transport uses the source repository's
push remote in an isolated scratch repository, with a bounded deadline and leases; clone-local remote
configuration and credentials are never used for that transport.

```toml
[custody]
push = true
remote = "origin"
ref_prefix = "wip/"
push_timeout_secs = 120
delete_remote_on_merge = true

[evidence]
store = "local"
# path = "/absolute/operator-owned/evidence" # default: platform state directory / evidence
include = ["spec", "final_review_summary"]
retain_days = 30
max_bytes_per_repo = 10485760
```

Other evidence kinds are `reviews`, `transcripts`, `checkpoint`, and `review_slices`. Archives contain a
manifest with file sizes and SHA-256 digests; permitted drops are `not_produced`, `absent`, and `over_cap`.
Archive publication is best effort. Choose a destination outside the clone, including through symlinks.
Creation and verification stream payloads through fixed-size buffers and retain only per-file metadata;
compressed output is staged on disk. Cap decisions still use compressed size, drop optional kinds in the
same order, and protect the spec and final review summary. At fixed file counts, the regression bound is
less than 16 MiB additional peak RSS when selected payloads grow from 16 MiB to 256 MiB (one and four
files); Linux tests measure each size in a fresh process. Retention and atomic publication remain unchanged.

After normal or already-integrated landing, the host checks the push record and rewrites the archive
with phase `merged`, while retaining the run operation lock. Merge deletes a clone only when all six
checks pass: config admission, remote run ref at exactly HEAD, clean custody status, readable external
evidence with matching identity and digests, the refs allowlist, and the repository shape allowlist.
Other branches and tags must have their exact objects retained by source refs (commit ancestry counts).
Stashes, notes, unknown ref namespaces, index flags, gitlinks, nested repositories (even ignored ones),
in-progress Git operations, and linked-worktree metadata keep the clone. Ordinary ignored cache files
are allowed.

A kept clone after landing prints each failed check and its path, for example:

```text
merge: landed; check 1: push disabled; clone kept at /path/to/impl-123-abcd
```

Landing still exits 0; inspect that clone before attempting cleanup. A clone dirty at initial preflight
continues to exit 1. With `delete_remote_on_merge = true`, leased deletion of the normal and dirty run
refs happens only after the clone was removed; failure is a warning and does not undo landing.
`storage reap --clones` uses that same Git custody/archive/ref/shape gate with each run's recorded
configuration. Missing or invalid checkpoint/configuration retains the clone. Ordinary ignored build output
follows the shared gate; a second evidence-directory copy is no longer required. Container absence is
queried from the run's recorded runtimes, including stopped containers; an unavailable runtime retains the
clone even under explicit remove. For chained origins, landing provenance is checked at the terminal root,
while custody uses the recorded immediate source.

Automatic merged reap requires an exact, unique `A2A-Run: <task_id>` / `A2A-Original: <clone HEAD>`
trailer pair reachable from source `main`. New exact-base and integrate-current landings normalize those
trailers, including conflicting supplied messages. An already-integrated no-op creates no empty commit.
Without trailers, equal stable patch IDs report high-confidence patch equivalence; otherwise all changed
paths (including deletions) matching together in one main commit within 14 days after the clone's last
commit report low-confidence content equivalence. Neither establishes run provenance. Reports give run,
path, source, confidence, matched commit/reason and deletion blockers; weaker/absent/unknown evidence
awaits a per-clone owner decision.

After inspecting the report, write an owner decision file and pass `--disposition-list /path/decisions.json`:

```json
{
  "authorized_by": "operator",
  "reason": "reviewed the parked clone report",
  "run_ids": ["impl-123-abcd"],
  "keep_run_ids": ["impl-456-ef01"]
}
```

`run_ids` explicitly removes named parked clones and their recorded owned normal/dirty remote `wip/`
refs. This is an authorized discard: merged classification and Git-state custody checks (remote, clean,
archive, refs and shape allowlists) are waived. Every live-use, operation-lock, protected-root, path-identity
and container safeguard still applies. Explicit keep and unspecified decisions preserve parked clones and
refs; contradictory keep/remove decisions refuse. Discard archives keep the actual terminal phase.
A missing source repository permits authorized local discard; the receipt reports remote cleanup as
unavailable. Existing source paths still receive the source containment and identity safeguards.
Fold receipts record deletion intent and outcome. Remote cleanup runs only after successful local removal,
uses the existing leases, and leaves a changed foreign ref alone with an incomplete-cleanup report.
The `[implement] clone_config_guard` policy described above applies to merge and its gate too.

### Parallel implementation flights

To keep several implementors in flight against one repo, freeze one base SHA and partition the work before
dispatch. Each task spec must own disjoint paths or named seams; give shared manifests, roadmaps, generated files,
and cross-cutting cleanup to a designated integration task. Launch every sibling with the same
`--base-ref <sha>` and shared config. Do not use `implement --merge` for these siblings.

After all siblings reach a terminal checkpoint, inspect them and integrate Approved results sequentially in
dependency order:

```bash
a2a-bridge merge <first-id> --onto main
a2a-bridge merge <next-id> --onto main --integrate-current
```

The explicit mode fetches current `main`, requires it to descend from the frozen base, three-way composes the
reviewed sibling delta without touching either checkout, creates one operator-authored linear commit, and
lease-pushes against the fetched commit. A conflict, divergence, or concurrent target move makes no target update
and keeps the clone; rerunning after a target-move refusal is a non-agent operation. Finish with the aggregate full
suite and a review of the combined base-to-target diff. See
[ADR-0040](adr/0040-parallel-implementor-flight.md) for the complete custody and ownership contract.

## Path + reload rules

- Keep codebase-specific configs, prompts, and workflows in the owning project
  repo, not in `a2a-bridge`. A typical layout is
  `tools/a2a-bridge/configs/` and `tools/a2a-bridge/prompts/` beside that
  project's source. Use `/tmp` (or `/private/tmp` on macOS) for disposable local
  runs. The `a2a-bridge` repo's `examples/` and `prompts/` are for generic
  bridge exemplars.
- Workflow `prompt_file` paths and a **relative** `[store] path` resolve relative
  to the **config file's directory** (so `serve --config /elsewhere/...` keeps
  prompts + task state beside the config, not in the launch CWD).
- Registry agent entries **hot-reload** when you edit the config. **Workflows, the
  server addr, and the store are read once at boot** — restart `serve` to change
  them.
- Run `a2a-bridge validate --config /path/to/a2a-bridge.toml` before handing a
  config to `serve`, `mcp`, or another agent. Use `--examples-policy deny` with
  repeated `--project-marker <text>` flags as a cleanup gate to reject
  project-specific material under an `examples/` directory.
- `a2a-bridge mcp` does not cancel in-flight workflows the moment stdin closes: it drains them for up to
  `[server] mcp_eof_grace_secs` (default 900; `0` = cancel immediately), then cancels the rest. SIGTERM/SIGINT
  during the grace shuts down at once. A run blocked on permission/elicitation cannot be answered after EOF and
  uses the whole grace unless `permission_timeout_ms` bounds it.
- Run `cargo run -p a2a-bridge -- validate --repo-hygiene` before committing
  changes in this repo to catch untracked or newly committed root workflow
  artifacts under `examples/` and `prompts/`.

## See also

- `examples/a2a-bridge.multi-agent.toml` — the canonical reference config.
- `docs/adr/0015-streaming-reattach.md` — `task watch` / detached live progress.
- `docs/adr/0014-session-cwd.md` — per-request repo targeting (`a2a-bridge.cwd`).
