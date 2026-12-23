# Release, provider refresh, and operator swap runbook

This runbook turns routine provider/model-pin refreshes, tagged releases, and local/operator
deployments into a repeatable, scripted procedure. It complements
[`provider-refresh-runbook.md`](provider-refresh-runbook.md) (compatibility policy and authority
boundaries) and the local operator's `SERVICE.md` (pause and rollback custody).

## Friction analysis (from the v0.4.0 and v0.5.0 refreshes)

Reviewing the December 2026 refresh and swap transcripts surfaced six repeatable friction points:

1. **Manual version/digest gathering** across npm (`claude-agent-acp`, declared `claude-agent-sdk`
   plus `claudeCodeVersion`, `codex-acp`, `codex`, `opencode-ai`), Kiro's stable manifest
   (`amd64` musl zip, `arm64` musl zip, `darwin` zip), and native host CLIs (`agy`, `claude`).
2. **Error-prone multi-file pin synchronization** across `reader.Containerfile`,
   `reader_dependency_pins.rs`, `opencode_container_contract.rs`, `claude-*-impl-settings.json`,
   `Cargo.toml`, and `Cargo.lock` (where `cargo generate-lockfile` can churn unrelated crates unless
   `cargo update --workspace --offline` is used).
3. **Host shell env leaks during local tests**: if `ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN`,
   or `CLAUDE_CONFIG_DIR` is exported in the interactive shell, expired-OAuth unit tests bypass the
   credential refusal unless scrubbed.
4. **Host npm nested-dependency traps**: `npm install -g @openai/codex@X` does not update the copy
   nested under `@agentclientprotocol/codex-acp/node_modules/@openai/codex`, and npm 11.19+/12 skips
   `opencode-ai`'s postinstall unless run explicitly.
5. **Ad-hoc per-swap scripts**: writing a fresh `deploy.zsh` and `start-serve.sh` per release caused
   hardcoded PID mismatches, missing scratch store directories, and duplicated verification logic.
6. **Authority boundary discipline**: billable `smoke` turns, release tagging with documented limits,
   and operator pause confirmation (`SERVICE.md`) must stay explicit operator decisions — scripts
   must automate mechanical work without silently assuming those authorities.

## Routine end-to-end procedure

### 1. Discover upstream versions (read-only, zero billing)

```bash
python3 tools/provider_refresh.py check
```

Inspect every reported update, Kiro archive SHA-256, and local CLI version. Check whether the
latest `@openai/codex` is within `@agentclientprotocol/codex-acp`'s declared range.

### 2. Create a clean branch and apply repository pins

```bash
git checkout -b chore/provider-refresh-X.Y.Z main
python3 tools/provider_refresh.py apply \
  --bridge-version X.Y.Z \
  [--opus-model claude-opus-X-Y] \
  [--sonnet-model claude-sonnet-X-Y]
```

Then manually update human-authored notes:
- `CHANGELOG.md`: add `## [X.Y.Z] - YYYY-MM-DD` (`.github/workflows/release.yml` requires this
  heading to publish GitHub release notes).
- `docs/onboarding.md` and `examples/*.toml`: update model/adapter comments if changed.
- `docs/compatibility.md`: add a dated section recording exact versions, provider-free catalog
  results, candidate image IDs, and honest `UNKNOWN` status for any unrun live prompt lanes.

### 3. Stage private host candidates and build dated container images

Install candidate npm adapters in a mode-`0700` scratch prefix under `/private/tmp` and run
provider-free `validate`, `models --json`, and `doctor --json` before touching production trees.

Build collision-resistant candidate images without moving `latest`:

```bash
python3 tools/provider_refresh.py image-build --apply
```

This builds `a2a-agent-reader:refresh-YYYYMMDD-HHMMSSZ-<hex>` and
`a2a-toolchain:refresh-YYYYMMDD-HHMMSSZ-<hex>` (verifying `READER_BEFORE == READER_AFTER`), never
touches `:latest`, holds an exclusive build lock and refuses to overwrite an existing tag, and
prints `READER_TAG`, `READER_IMAGE_ID`, `TOOLCHAIN_TAG`, `TOOLCHAIN_IMAGE_ID`, and image labels.
Record the resulting immutable image IDs in `docs/compatibility.md`.

### 4. Run deterministic local gates (clean environment)

Stage any edits under `examples/` or `prompts/` first (required by `validate --repo-hygiene`),
then run:

```bash
python3 tools/provider_refresh.py verify-local
```

This scrubs host Claude auth env overrides, sets `CARGO_INCREMENTAL=0`, and runs `cargo fmt`,
`cargo clippy --workspace --all-targets -- -D warnings`, `cargo deny check`,
`validate --repo-hygiene`, `compatibility validate`, and `cargo nextest` + doctests.

### 5. Open PR, merge when green, tag, and verify release artifacts

```bash
git push -u origin HEAD
gh pr create --fill
gh pr checks --watch
gh pr merge --merge
git checkout main && git pull --ff-only
git tag -a vX.Y.Z -m "Release vX.Y.Z"
git push origin vX.Y.Z
```

Wait for `.github/workflows/release.yml` to finish, then verify `SHA256SUMS` against all three
published archives (`aarch64-apple-darwin`, `x86_64-unknown-linux-gnu`,
`aarch64-unknown-linux-gnu`) in a scratch directory.

### 6. Upgrade host provider deps, promote images, and swap local + operator service

**Gate:** confirm with the operator that submissions are paused and no warm contexts or detached
tasks are owned (`SERVICE.md`). Never bypass `--confirm-paused`.

1. Build the release binary from the exact merged `main` commit and install it under
   `$OPERATOR_DIR/releases/<sha16>/a2a-bridge`:

   ```bash
   CARGO_INCREMENTAL=0 cargo build --release --locked -p a2a-bridge
   sha="$(shasum -a 256 target/release/a2a-bridge | awk '{print $1}')"
   rel_dir="$HOME/Library/Application Support/a2a-bridge/operator/releases/${sha:0:16}"
   install -d -m 700 "$rel_dir"
   install -m 755 target/release/a2a-bridge "$rel_dir/a2a-bridge"
   ```

2. Archive prior host packages and upgrade host npm + nested ACP packages and `kiro-cli` to the
   exact repository pins (requires `--confirm-paused`, refuses to reuse an existing rollback
   directory, and checks `/metrics` for zero active/queued turns plus JSON-RPC `ListTasks` for
   zero non-terminal tasks right before mutating host packages):

   ```bash
   python3 tools/provider_refresh.py host-upgrade \
     --apply \
     --confirm-paused \
     --rollback-dir "$HOME/Library/Application Support/a2a-bridge/operator/swap-$(date +%Y%m%d)/host-rollback"
   ```
3. Promote the verified Docker images by setting `READER_IMAGE_ID` and `TOOLCHAIN_IMAGE_ID` from
   the `image-build --apply` output above while retaining the previous dated rollback tags:

   ```bash
   READER_IMAGE_ID="sha256:<recorded-reader-image-id>"
   TOOLCHAIN_IMAGE_ID="sha256:<recorded-toolchain-image-id>"
   docker tag "$READER_IMAGE_ID" a2a-agent-reader:latest
   docker tag "$TOOLCHAIN_IMAGE_ID" a2a-toolchain:latest
   ```

4. Prepare the candidate operator config (`a2a-bridge.toml`) with the new immutable image IDs
   (`sha256:...`) and updated Claude settings JSON, then execute the fail-closed swap script:

   ```bash
   tools/operator_swap.zsh \
     --swap-dir "$HOME/Library/Application Support/a2a-bridge/operator/swap-$(date +%Y%m%d)" \
     --release-bin "$rel_dir/a2a-bridge" \
     --candidate-config /path/to/candidate.toml \
     --sonnet-settings deploy/containers/claude-sonnet-impl-settings.json \
     --expected-version X.Y.Z \
     --confirm-paused
   ```

5. Record the new release SHA-256, config SHA-256, image IDs, and rollback targets in
   `$OPERATOR_DIR/SERVICE.md` and `$SWAP_DIR/HANDOFF.md`, then notify the operator that
   submissions may resume.

## Rollback

Never use a floating tag or `latest` for rollback. After a coordinated pause:
1. Remove the upgraded npm package directories (`@agentclientprotocol/claude-agent-acp`,
   `@agentclientprotocol/codex-acp`, `@openai/codex`, `opencode-ai`) under `$NODE_PREFIX/lib/node_modules`,
   then extract `host-rollback/prev-node-modules.tgz` into `$NODE_PREFIX/lib/node_modules` and
   restore `host-rollback/kiro-cli.prev` to `~/.local/bin/kiro-cli` if host CLIs changed.
2. Retag the previous dated Docker images (`a2a-agent-reader:refresh-<prev>`,
   `a2a-toolchain:refresh-<prev>`) back to `:latest`.
3. Re-run `tools/operator_swap.zsh` pointing `--release-bin` at the prior
   `releases/<prev-sha16>/a2a-bridge`, `--candidate-config` at `$SWAP_DIR/a2a-bridge.pre-swap.toml`,
   and `--expected-version` at the prior version.
