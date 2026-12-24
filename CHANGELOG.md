# Changelog

All notable changes to this project are documented in this file. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/). This project is pre-1.0: no
API/config stability guarantees yet, but breaking changes are called out explicitly per
release (see [`docs/adr/`](docs/adr/) for the full architectural record).

## [Unreleased]

## [0.5.3] - 2026-12-23

### Added

- Added MCP surface parity for warm-context `fork_from`, cross-provider
  `handoff_from`, and read-only `handoff_preview` on `a2a-bridge mcp` (9 tools
  total), with dedicated `"mcp"` transcript isolation, verbatim handoff seed
  framing, unified pre-prompt attempt settlement, and tightened `continue`
  argument validation (#293).

### Changed

- Upgraded pinned `a2a-lf` protocol SDK from `0.3.0` to `0.4.4` (#294).

### Fixed

- Hardened `FileConfigSource::watch()` for macOS FSEvents (`Flag::Rescan`,
  `IN_CLOSE_WRITE`, and permission/ownership metadata recovery), startup-byte
  deduplication with unconditional startup reconciliation, and bounded
  clock-capped trailing-edge debounce with `carry_signal` and zero-budget
  protection, stabilizing `governance_served.rs` on macOS (#294).
- Ensured `a2a-bridge mcp` triggers clean coordinator shutdown on stdout
  `BrokenPipe` write/flush errors (#293).

## [0.5.2] - 2026-12-23

### Added

- Added warm-session enumeration (`GET /admin/sessions`, `SessionList` RPC,
  `a2a-bridge session list`) and graceful admission drain (`GET/POST /admin/drain`
  with optional `[server] admin_token_env` bearer auth and `--auto-drain` in
  `tools/operator_swap.zsh`) (#289).
- Added non-exact-PONG diagnostic fields (`text_chunk_count`,
  `final_answer_chunk_count`, `contains_pong`) and opt-in
  `--include-redacted-output-preview` to `a2a-bridge smoke` (#288).
- Extended `tools/provider_refresh.py` with OpenRouter free+tools drift checks,
  collision-resistant `image-build`, and guarded `host-upgrade`, wired
  `tools/provider_refresh_test.py` into CI, and upgraded GitHub Actions to
  Node 24-native versions (#288, #289).

### Fixed

- Recorded adapter-resolved raw model IDs in additive
  `UsageAttributionV1.resolved_raw_model` (preserving frozen billing keys and
  redacting delivered credentials) and unified registry/billing reload generations
  atomically across direct, warm, fork, compaction, fallback, and workflow paths
  (#211, #212, #291).
- Drained in-flight sibling workflow nodes on `run_node` errors and hardened SSE
  disconnect handling so fatal terminal results are not lost behind buffered
  events (#195, #230, #290).
- Retained mid-stream test failure lines in `bridge-controller::verify::truncate_output`
  (#223), made containerized Python `uv venv --clear /cache/venv` verification
  idempotent (#182), and cleared OpenCode / direct-CLI `doctor` provenance
  false-warn noise (#179, #288).

## [0.5.1] - 2026-12-22

### Added

- Added routine release and operator-swap tooling and documentation:
  `docs/release-and-operator-swap-runbook.md`, `tools/provider_refresh.py`
  (`check`, `apply`, `verify-local`), and `tools/operator_swap.zsh`.

### Changed

- Bumped Claude container model pins to Opus 5.6 and Sonnet 5.6: updated
  `deploy/containers/claude-sonnet-impl-settings.json` to `claude-sonnet-5-6`
  and added `deploy/containers/claude-opus-impl-settings.json` pinned to
  `claude-opus-5-6`.
- Refreshed the shared reader and implementor harnesses for serve, CLI and MCP:
  Claude ACP `0.119.2` with Agent SDK `0.3.355` (bundled Claude Code `2.1.355`),
  Codex ACP `2.17.0` with Codex `0.179.0`, OpenCode `1.19.6`, Kiro CLI `3.14.0`,
  and host Antigravity `agy` `1.6.2`. See [compatibility](docs/compatibility.md)
  for verification limits.

## [0.5.0] - 2026-12-16

### Added

- Select Google Antigravity with `init --agents antigravity`. The bridge runs
  `agy acp` using the host CLI login and settings. Existing defaults are unchanged.
- Switch models within eligible warm ACP sessions (#266) and preview or transfer
  a conversation between compatible ACP agents with `--handoff-from` (#267).

### Fixed

- Route warm cancellation to the owning turn and bound session setup (#275).
- Fence recovery claims and terminal writes against concurrent or stale owners (#261).

### Verification

- The Antigravity host smoke passed on Apple silicon with `agy` 1.5.31.
  The full pinned matrix, floating canaries and live container prompts were
  not rerun for this release. See [compatibility](docs/compatibility.md).

## [0.4.0] - 2026-12-11

### Changed

- Refreshed the shared reader and implementor harnesses for serve, CLI and MCP.
  Codex ACP 2.14.0 uses Codex 0.177.3. Claude ACP 0.117.1 uses Agent SDK 0.3.341
  with Claude Code 2.1.341. OpenCode is 1.19.6 and Kiro CLI is 3.10.2.
  See [compatibility](docs/compatibility.md) for verification limits.


- Bundled SQLite is now 3.54.1 (`rusqlite` 0.41, `libsqlite3-sys` 0.39), clearing RUSTSEC-2026-0459 (CVE-2026-119375,
  uninitialized page-cache memory returned when a database is opened with a sibling `-wal` file of a different page
  size). Store behaviour is unchanged. The history-database authorizer is now installed fallibly: a failed install
  fails the open as a ledger error instead of leaving the connection unrestricted. `deny.toml` allows `Zlib` for
  `foldhash`, which the new `rusqlite` pulls in.
- Reader and toolchain images pin codex-acp 2.3.0 (Codex 0.164.0) and claude-agent-acp 0.97.0 (Agent SDK 0.3.310 /
  Claude Code 2.1.310); they were 2.2.2 / 0.162.1 and 0.93.0 / 0.3.300 / 2.1.300. The containerized example adds an
  `impl-terra` implementor pinned to `gpt-6.1-terra`. Host, reader and `container_rw` fixed-`PONG` lanes passed; see
  `docs/compatibility.md`.
- Reader and toolchain images pin claude-agent-acp 0.93.0 with Agent SDK 0.3.300 / Claude Code 2.1.300
  (was 0.90.0 / 0.3.296 / 2.1.296). New `deploy/containers/claude-sonnet-impl-settings.json` pins the
  `sonnet` alias to `claude-sonnet-5-5` for containerized Claude implementors and reviewers. Host, reader
  and `container_rw` fixed-`PONG` lanes passed; see `docs/compatibility.md`.
- ACP turns outside a workflow are now bounded by default (#47). Served unary turns (`message/send`,
  and so `submit`), served session turns and `implement` turns end after 30 minutes without activity
  while no tool call is open and no permission request is pending (`acp.prompt.silence_cutoff`), and
  after 2 hours whatever is open (`acp.prompt.work_cutoff`). Before, a served turn whose agent went
  silent had no bound at all. Activity is any ACP `session/update`, empty thought chunks included,
  except a usage update that repeats the previous one's totals and cost, plus the arrival or the
  resolution of a permission request. A tool call that is `pending` or `in_progress`, or a pending
  permission request, pauses the silence clock, so a long `cargo test` never trips it; the clock
  restarts when the last one closes. Both endings are fatal `Timeout` failures that may follow an
  accepted prompt and are never retried; the bridge sends `session/cancel`. When the agent ignores
  it past `cancel_grace`, the turn still fails and its connection takes no new prompt, but the
  shared agent process is terminated only once no other session's turn is running on it, so one
  hung session does not cut the others short (the `[agents.watchdog]` still terminates at once).
  A diagnostic journal stalled on recording the start of the turn's stream does not hold a bounded
  turn open either: once the turn's cancellation has settled, it waits at most 5 s more for those
  records, then reports its failure and frees its session. The records, and the failure's own
  record after them, are finished in the background for up to 5 minutes, and how that ends is
  traced. A turn the agent had already finished then fails with `acp.prompt.start_records_pending`
  (`Persistence`) rather than completing, as when those records fail. A served unary turn sent with
  `a2a-bridge.client_watching=true`, as `submit` does while its heartbeat is on, has no default work
  cutoff (see Added); every other such turn gets the 2-hour one. Workflow
  node turns, preflight included, carry no turn work cutoff and keep the workflow's own deadlines;
  their silence cutoff is the next entry. The legacy `[agents.watchdog]` keeps its semantics and its
  `acp.prompt.watchdog_timeout` code and runs alongside; when bounds fall due at the same instant
  the watchdog is reported first, then the work cutoff, then silence.

- Workflow node turns, preflight included, now end after a silence cutoff too. Admission
  (local `run-workflow`, and served, detached and batch workflows) freezes it into the run's
  controls: the node agent's `[agents.liveness] silence_cutoff_secs`, else 30 minutes, unless the
  workflow or the invocation sets one. A node that trips it ends `TimedOut` with
  `acp.prompt.silence_cutoff` and is never retried, even with `retry`. The workflow's 2-hour work
  cutoff is unchanged and node turns still carry no turn work cutoff. Runs frozen before this
  change keep no silence cutoff when resumed, as does the `implement` review-the-diff workflow,
  which runs without frozen controls. The frozen value is a new spelling inside the unchanged
  run-policy schema version, so a binary older than this one cannot decode the run-policy records
  that new workflow runs with a silence cutoff write (accepted rollback limit), and every new
  automatic run's controls fingerprint changes, re-partitioning automatic history; manual
  fingerprints do not move.

- Reader and toolchain images pin codex-acp 2.2.2 with Codex 0.162.1 (was 1.13.1 / 0.157.1) and
  claude-agent-acp 0.90.0 with Agent SDK 0.3.296 / Claude Code 2.1.296 (was 0.81.2 / 0.3.280 /
  2.1.280). codex-acp 2.2.2 advertises `gpt-6.1-sol`. Host and reader fixed-`PONG` lanes passed for
  both adapters; see `docs/compatibility.md`.

### Added

- A served context can be forked. `message/send` (unary and streaming) accepts the bridge-private metadata key
  `a2a-bridge.fork_from`, an idle warm context id, and `a2a-bridge submit` gains `--fork-from <id>`. The message
  runs as the first turn of a NEW context (`message.contextId`, allocated and returned if omitted) on an agent
  session forked from the source's with ACP `session/fork`, so many independent conversations can start from one
  warm history and share its provider prompt cache. The new context takes the source's agent and effective
  config plus the message's `a2a-bridge.{model,effort,mode,cwd}`; the source is untouched and the source and each
  fork expire, release, cancel and are accounted independently. Refusals (unknown, expired or busy source,
  target in use, adapter without `session/fork`, API, `container_rw`, containerized-reader, workflow, fan-out or
  delegation backends, cwd outside `allowed_cwd_root`) precede any provider work and carry a stable
  `error.data.reason`. `models --json` and the Agent Card report `"fork": true` per agent from the adapter's
  `initialize` response. Enables `agent-client-protocol` feature `unstable_session_fork`. MCP-surface fork is a
  follow-up.
- `submit` and `run-workflow` (local and `--serve`) print a heartbeat while the run is in flight: one
  stderr line per beat, first after 60 s and then every 60 s, never anything on stdout, for example
  `[heartbeat] elapsed=14m00s turns=1 agent=codex last_activity=2m10s open_tool="cargo test"
  tool_kind=execute tool_age=9m02s silence=paused cutoff=30m`. Each in-flight turn of the run is
  listed (its agent, the time since its last activity, its oldest open tool call, whether the
  silence clock is paused, and its silence and work cutoffs); `turns=0` means none is in flight.
  The tool title and kind come from the agent, so they are truncated on a UTF-8 boundary and then
  escaped JSON-style (quotes, backslashes and every control character, ESC included): a beat is
  always one line and cannot drive the terminal. `--heartbeat-secs <n>` sets the interval (`0` is
  off), `--no-heartbeat` turns it off, and `A2A_BRIDGE_HEARTBEAT_SECS` sets it when neither flag is
  given. A local `run-workflow` reads the turns in-process. `submit` and `run-workflow --serve` ask
  the server with the new bridge-private, read-only `TaskLiveness {taskId}` JSON-RPC method (the
  same authorization as `AttemptStatus`; `{turns: [...]}`, or `TaskNotFound` while no turn is in
  flight); `--serve` also reports the age of the last SSE frame. Every poll has its own deadline,
  `min(10 s, interval / 2)`: a poll that times out or fails, or a server older than this change
  ("method not found"), gives that beat as `[heartbeat] elapsed=… liveness=unavailable`, and the
  next beat polls again. `submit` keeps its single unary `SendMessage` and its output.
- Per-request turn liveness for served `message/send` and `message/stream` turns, as
  `message.metadata` strings: `a2a-bridge.silence_cutoff_secs` and `a2a-bridge.work_cutoff_secs`
  (`"off"`, `"0"` or whole seconds up to 30 days, through the shared liveness parser) override the
  agent's `[agents.liveness]` for that turn, and `a2a-bridge.client_watching` (`"true"`/`"false"`)
  marks a unary turn as watched. A watched turn has no default work cutoff, because a unary turn
  dies with its client: closing the connection drops the request, which cancels the ACP prompt
  (`session/cancel`). Only unary `message/send` honours `client_watching`; streaming requests and
  served workflows ignore it, and workflows ignore all three keys, keeping their own frozen policy
  and 2-hour cutoff. A `fan-out` request applies the keys to its local leg, registered under the task
  id for `TaskLiveness`: a unary fan-out's dropped request drops that leg, so it honours
  `client_watching`, while a streaming one ignores it. Every value must be a JSON string; a native
  number (`0` included), boolean, null, array or object, like any other invalid value, is refused as
  `InvalidRequest` before any work starts.
  `submit` sends `client_watching=true` while its heartbeat is on, so `--no-heartbeat` (or
  `--heartbeat-secs 0`) keeps a script's turn on the 2-hour backstop.
- `[[workflows]] silence_cutoff = "off" | <secs>` and `run-workflow --silence-cutoff <secs|off>` set
  the silence cutoff of a workflow's node turns: whole seconds up to 30 days through the shared
  liveness parser, `"off"` (or `0`) for none. The flag beats the workflow's value, which beats the
  agent default; an explicit off at either level stays off. `--silence-cutoff` is refused with
  `--serve`.
- `[agents.liveness]` sets an agent's turn bounds: `silence_cutoff_secs` and `work_cutoff_secs`, whole
  seconds up to 30 days, `0` for off, an absent field keeping the built-in 30-minute and 2-hour
  defaults. One parser checks every liveness duration, refusing anything over 30 days. The table is
  part of the frozen provider-effect identity only when it is set, so entries without it keep the
  identity they already had. Automatic workflow admission accepts it (it still refuses
  `[agents.watchdog]`), and `container_rw` agents forward it to the inner backend that serves their
  turns.
- `[[agents]]` entries for `codex-acp` can set `rename_new_sessions = true` (default `false`) to stop
  the adapter's title-generation thread. After a new session's first turn the adapter starts a second
  codex thread, spends one model turn on it to generate a title, and never unsubscribes it; the bridge
  has no id for that thread, so neither `session/close` on release nor anything short of adapter exit
  ends the MCP server processes it started. With the option on, the bridge sends the adapter's own
  slash command, `/rename <name>` as a `session/prompt`, once to each agent session it mints, after
  mode, model and effort have settled and before the session can serve a turn. The adapter answers it
  locally without a model turn and then skips title generation. The name is derived from the bridge
  session key and is what the thread is listed under in codex's own session list. The rename is
  best-effort: one attempt, bounded at 5 s, never retried, and it never fails the mint. Whatever
  comes of it, the same session is published as it would be without the step, and a refused,
  unanswered or cut-off rename is recorded only as a typed trace event. Updates the adapter sends
  for the session before the rename exchange has ended reach no turn; output it sends late for a
  rename it left unanswered past the bound can reach the session's first turn. Validation rejects
  the option for any other `cmd`, where the text would reach the model as a prompt; a hot reload
  that changes it respawns the agent's adapter; and model-catalog probes never rename. The option is
  part of the frozen provider-effect identity, so a workflow run frozen under one value refuses an
  entry reloaded with the other as a config mismatch; entries that leave it off keep the identity
  they already had. The option relies on the adapter's `/rename` command as measured on codex-acp
  1.13.1 and 2.2.2: see [`docs/compatibility.md`](docs/compatibility.md) before enabling it on
  another version.

### Fixed

- `serve` startup now re-probes, once, every agent whose model-catalog probe failed, after a fixed
  3 s delay and with the same 20 s per-agent bound, still before the listener binds. An agent that
  recovers is on the first Agent Card; one that fails again stays omitted until `SIGHUP`, as before.
  Agents that succeeded are not probed again, a startup with no failures adds no delay, and nothing
  runs in the background. Startup can take up to one retry delay plus one probe timeout longer when
  an agent fails. Each failed probe now logs one WARN event naming the agent, probe strategy, phase,
  failure category (for example `timeout` or `process_exit`), attempt, and the bounded, redacted
  deepest cause; a recovery logs one INFO event. With `RUST_LOG` unset, `serve` now defaults to WARN
  instead of ERROR so these events appear without configuration; an explicit `RUST_LOG` still wins,
  and every other subcommand keeps its ERROR default. A `kiro-cli chat --list-models` probe child
  that is still running when its probe times out is now killed instead of outliving the probe.
  Previously a restart could leave kiro off the first card with no record of why.
- `serve` and `mcp` now retire an agent's shared adapter process once no registry lease has used it
  for `[server] adapter_idle_ttl_secs` (default `300`; `0` disables). Warm-session expiry
  (`warm_idle_ttl_secs`) only cancelled and released the bridge-side handle, so the single adapter
  process — and every agent-side thread/session child it created, such as codex's per-thread MCP
  servers — previously lived until `serve` restarted, because the bridge never closed the agent-side
  session (codex releases a thread's MCP servers about 60 s after ACP `session/close`). The
  idle slot is swapped for a cold one and its backend retired through the existing lease-drain
  path, so the next request respawns the adapter. A lease taken inside the window restarts the
  clock, and no resolve is ever handed a lease on a slot being retired. Non-serve commands
  (`run-workflow`, `implement`, `smoke`, compatibility) keep retiring their runner at end of run.
- Releasing a backend session (warm-session idle expiry, `session release`, `session clear`,
  compact, reset, release-all) now also sends ACP `session/close` for every agent-side session the
  bridge minted for it, when the agent advertised `sessionCapabilities.close` at initialize and the
  adapter connection is still usable. Release used to stop at `session/cancel` plus dropping
  bridge-side state, so agent-side sessions — and codex's per-thread MCP server processes — lived
  until the shared adapter exited, which idle adapter retirement cannot bring about while
  overlapping sessions keep the adapter leased. The close goes out after the cancel, and only once
  nothing is still acting on the session under its turn lock, such as a turn that cancel is still
  unwinding. A prompt that had picked the session but not yet put its turn on the wire when release
  began does not start one: it fails with `acp.prompt_start.session_released`, and the next call
  mints a fresh session. A session whose `session/new` or mode/model setup is still in flight when
  release runs is never published: release waits for it and closes it, and one that outlives the
  wait is closed when its mint settles. It is best-effort in that it never fails or holds up
  release: the caller's wait is bounded by the existing cancel grace, whatever the closes are still
  waiting for, and never includes the agent's answer. The grace does not give a close up, though: a
  close that cannot go out yet stays pending in the background until the session's turn lock is
  free or the adapter is torn down, and each close's answer is awaited there for one grace from
  when it was sent. A rejected or unanswered close, or one ended by adapter teardown, is recorded
  only as a typed trace event, and release's result is unchanged. Measured against codex-acp 1.13.1
  and 2.1.1, a session's MCP server exits about 60 s after its own `session/close` while other
  sessions on the same adapter stay open.
- A turn whose agent process the bridge terminates, because the agent ignored the `session/cancel`
  of an `[agents.watchdog]` bound or a silence or work cutoff past `cancel_grace`, now ends with
  that failure (`acp.prompt.watchdog_timeout`, `acp.prompt.silence_cutoff` or
  `acp.prompt.work_cutoff`) and a terminal event. The turn's check of the agent process after the
  termination panicked on the child the termination had already taken, so the client's stream
  ended with neither, and the coordinator's check after the turn could panic the same way. Both now
  record the process's liveness as `unknown`: they saw no exit status, and the termination may
  still be reaping the child.
- A served unary `message/send` turn now records turn metrics like a streaming one (#47): one
  turn-started event, then exactly one turn-finished (`success`, `failed`, or `canceled` for an
  abort or a caller that disconnects mid-turn) and one final-usage event with the turn's last usage
  snapshot. It previously recorded none, so unary turns were missing from the turn log, latency,
  outcome and usage metrics, and `bridge_turns_in_flight`. Separately, a `/rename` at session mint
  that the adapter answers with success after the connection was fenced is now traced as
  `acp.session_rename_interrupted` (WARN), like a late error or timeout, instead of
  `acp.session_rename_acknowledged`.

## [0.3.1] - 2026-07-30

### Fixed

- `serve` now recognizes the two complete v0.2.1 pre-history task-store profiles (the tagged
  release and the previously served operator schema) as eligible writable migration sources. The
  configured-history upgrade preserves existing task, session, journal, checkpoint, and turn-log
  rows while atomically adding the empty history allocation; read-only history access still reports
  `Migration`, and mixed, partial, or later schemas remain fail-closed as `Corruption` without
  database mutation. Admission binds exact column order and is repeated inside the same
  `BEGIN IMMEDIATE` transaction as migration, including a fresh empty-schema check when the path was
  initially absent, so a concurrent writer cannot substitute an unknown database before bridge DDL.

## [0.3.0] - 2026-07-29

### Added

- A bounded compatibility system now validates and runs exact pinned bridge-smoke contracts, resolves
  provider-free floating-current candidates, compares retained evidence, enforces per-case budgets, and
  schedules canaries through durable admission and evidence-retention state. Pinned configs are digest-gated
  before provider spawn; reader provenance binds immutable image package labels and the minimal Fable
  settings file's SHA-256.
- The fixed-prompt `smoke` command records private schema-versioned live evidence, while `fallback-plan`
  can prepare a separately authorized, object-identity-guarded host verification after a classified reader
  failure.
- Experimental attested-prefix harvesting adds a capability-negotiated Codex ACP wrapper, default-off
  `harvest_sanitization` workflow configuration, atomic raw-output and decision auditing, and committed
  effective-body delivery at the workflow fan-in boundary.
- Implement and workflow inputs receive a native warning-only brief lint, with `--strict-brief` available
  when unsupported evidence claims should block dispatch.

### Changed

- Workflow node TOML parsing now rejects unknown keys. Pre-Task-F configs with stray keys under
  `[[workflows.nodes]]` must remove or rename them before startup; use only `id`, `agent`, one prompt
  source, `inputs`, `retry`, and `harvest_sanitization`.

- Reader and writable-toolchain images now pin and assert Codex ACP 1.1.7 with Codex 0.145.0 and Claude
  ACP 0.63.0 with Agent SDK 0.3.220 and bundled Claude Code 2.1.220. Their non-secret exact identities are
  published as bounded-inspection image labels, and the toolchain independently pins
  `basedpyright` 1.39.8 without a location-dependent mise shim.

### Fixed

- Compatibility release gates now target the promoted Codex ACP 1.1.7 / Codex 0.145.0 and Claude ACP
  0.63.0 / Agent SDK 0.3.220 host and reader paths with Luna/Sonnet, while preserving the former Sol/Fable
  rows explicitly as historical controls. Standalone and workflow smokes both require byte-exact `PONG`.
- Workflow preflight no longer falls through to a second model after prompt acceptance: empty, non-`PONG`,
  cancelled, and broken-stream terminals are sticky. Ordinary cold and warm workflow turns likewise never
  replay an accepted empty final, even when a retry policy or a fresh checkout could recover. Reader-impact
  scheduling derives its subset from the same typed claimed-support inventory, avoiding stale model-era IDs.
- The package explicitly keeps `a2a-bridge` as its default binary, so documented `cargo run -p a2a-bridge -- …`
  operator and hygiene commands remain unambiguous alongside the new attested wrapper binary. Warm dispatch
  also arms its completion owner before fallible turn-ID setup so an identity failure cannot strand a session
  in `Running`.
- The attested Codex ACP wrapper now preserves untouched LF, CRLF, and final EOF-delimited frames byte for
  byte in both proxy directions and in spill-to-disk buffering.
- Bridge-managed agents can no longer accidentally recurse into the bridge's external-controller MCP
  surface. Direct `[[agents.mcp]]` loopback configurations are rejected, every managed MCP delivery carries
  a reserved depth marker, and marked `a2a-bridge mcp` invocations refuse before config, store, or coordinator
  work while ordinary external MCP clients remain supported.
- Production container-backed ACP starts now distinguish a runtime object that never left its pre-start
  state from an ACP initialization failure. The bridge reports that condition as a typed container-runtime
  fallback candidate, terminates the exact supervised runtime client before one named-container reap, and
  arms that ordered cleanup before the first cancellable post-spawn await so an initializing task cancelled
  before failure classification cannot strand the named container. Cancellation or ordinary-error
  settlement during Tokio runtime shutdown retains the same independent joined thread/runtime cleanup
  owner instead of handing either flight back to the shutting reactor. Legacy reap callbacks remain detached.
- Compatibility canaries now reject additional credential-shaped prerequisite names, surface negative,
  non-finite, or non-USD costs against the USD-denominated cap as sticky blocking observations, and
  directly cover final-sibling same-name replacement before aggregate publication. Ambiguous duplicate
  Fable-settings destinations no longer report exact provenance.
- Claude smoke/doctor preflight now reads only bounded, non-secret OAuth shape/expiry metadata and blocks
  expired or short-runway credentials before adapter spawn. This prevents an automated isolated-credential
  sync from turning an already expired host token into a billable host/reader failure. Host preflight honors
  an absolute `CLAUDE_CONFIG_DIR`, rejects ambiguous empty/relative overrides, and starts the absolute smoke
  deadline before provenance and orphan recovery so an accepted runway cannot age behind a fresh timeout.
  One deadline-first primitive prevents resolution, configure, prompt, or drain from receiving an inner-first
  poll after expiry, while truthy pinned Claude third-party provider selectors bypass first-party file OAuth
  without weakening mounted-reader checks. Deadline refusal now counts configure/prompt calls only after the
  corresponding future is polled and preserves the exact failed and last-completed phases without falsely
  claiming prompt acceptance.

## [0.2.1] - 2026-07-10

### Fixed

- Containerized and already-logged-in Codex agents can declare `pre_authenticated = true`, preventing
  the bridge from re-invoking codex-acp's interactive ChatGPT browser login before `session/new`.
  Shipped Codex configs now use the setting, restoring gpt-5.6-sol model/effort selection and prompt
  turns with codex-acp 1.1.2 in browserless containers.

## [0.2.0] - 2026-07-03

### Changed

- **Relicensed Apache-2.0 → AGPL-3.0-only**, while the project had a single copyright
  holder, plus a Contributor License Agreement (CLA) and a CONTRIBUTING.md stating the
  "maintained, not (yet) supported" stance (`45bf05b`).
- **Wave 1 — runtime & CI hardening** (`0d4d12c`): SQLite opened with WAL +
  `synchronous=NORMAL` + `busy_timeout` (warn-not-fail); the `Configuring` claim-state
  fix so lazy agent spawn no longer holds the registry lock across resolve; worktree
  git invocations moved off the async runtime onto `tokio::process`; CI toolchain
  pinned to 1.94.0 with the workspace MSRV inherited by every manifest.
- **Wave 2 — identity & docs** (`db4a8b3`): README rewritten to current capability
  (command table, crate table, troubleshooting, sample output); 172 one-shot
  dev-process artifacts moved (pure renames) into `docs/history/`, shrinking the
  workflow-artifact hygiene allowlist 208 → 37; ADR-0032 sandbox tier model plus
  example tier presets; AGENTS.md/onboarding.md synced to the current CLI.
- **Wave 3 — CLI polish, doctor, A2A wire safety** (`18e1c5a`): uniform `--help` across
  every subcommand via dispatcher-level interception; `a2a-bridge doctor`, a
  read-only bounded preflight (9 checks, host-vs-sandbox aware, `--json`); A2A golden
  wire fixtures pinning the `a2a-lf` SDK boundary (redaction, `TaskSpecInvalid`
  passthrough, ordered SSE frame contract).

### Removed

- **BREAKING:** silent config auto-write removed. Bare `a2a-bridge` / `serve` / `mcp`
  invocations that can't resolve a config now error instead of scaffolding one —
  `init` is the only command that writes a config file.

## [0.1.0]

The pre-relicense era: the initial ACP↔A2A bridge (multi-agent registry, warm ACP
sessions, the workflow DAG engine with fan-out/pipeline/fan-in, containerized
sandboxing, streaming task reattach, and the MCP/Coordinator surface), built as a
sequence of increments and slices under the original Apache-2.0 license before this
project adopted semantic versioning. Not retroactively tagged — see
[`docs/adr/`](docs/adr/) for the architecture decisions and
[`docs/history/`](docs/history/) for the detailed increment/slice archaeology.
