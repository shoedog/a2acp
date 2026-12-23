#!/bin/zsh
# Reusable, fail-closed coordinated swap helper for the local operator a2a-bridge service.
#
# Authority boundary:
# - Requires either --auto-drain (uses POST /admin/drain to reject new turns with 503, waits for
#   active work to settle, verifies zero idle warm sessions unless --allow-drop-idle-sessions is
#   explicitly passed, captures verified SQLite backups while quiescent, then requests clean exit)
#   or explicit --confirm-paused (for older servers without /admin/drain).
# - Runs zero billable provider prompts.
# - Checks backup destinations before draining/stopping the live service, swaps binary and config
#   atomically in the existing tmux pane, verifies Agent Card, live SQLite integrity, CLI symlinks,
#   and MCP initialize/tools/list.

set -euo pipefail
umask 077

usage() {
  cat <<'EOF'
Usage:
  tools/operator_swap.zsh \
    --swap-dir <new-private-dir> \
    --release-bin <absolute-path-to-release-binary> \
    --candidate-config <absolute-path-to-validated-candidate-toml> \
    --expected-version <semver> \
    (--auto-drain [--allow-drop-idle-sessions] | --confirm-paused) \
    [--operator-dir "$HOME/Library/Application Support/a2a-bridge/operator"] \
    [--url http://127.0.0.1:18080] \
    [--tmux-session a2a-bridge-operator] \
    [--sonnet-settings <candidate-sonnet-settings.json>] \
    [--drain-timeout-secs 120] \
    [--dry-run]
EOF
}

operator_dir="$HOME/Library/Application Support/a2a-bridge/operator"
url="http://127.0.0.1:18080"
tmux_session="a2a-bridge-operator"
admin_token="${A2A_BRIDGE_ADMIN_TOKEN:-local-readiness}"
swap_dir=""
release_bin=""
candidate_cfg=""
expected_version=""
sonnet_settings=""
confirm_paused=0
auto_drain=0
allow_drop_idle=0
drain_timeout_secs=120
dry_run=0

while (( $# > 0 )); do
  case "$1" in
    --swap-dir) swap_dir="$2"; shift 2 ;;
    --release-bin) release_bin="$2"; shift 2 ;;
    --candidate-config) candidate_cfg="$2"; shift 2 ;;
    --expected-version) expected_version="$2"; shift 2 ;;
    --operator-dir) operator_dir="$2"; shift 2 ;;
    --url) url="$2"; shift 2 ;;
    --tmux-session) tmux_session="$2"; shift 2 ;;
    --sonnet-settings) sonnet_settings="$2"; shift 2 ;;
    --drain-timeout-secs) drain_timeout_secs="$2"; shift 2 ;;
    --confirm-paused) confirm_paused=1; shift ;;
    --auto-drain) auto_drain=1; shift ;;
    --allow-drop-idle-sessions) allow_drop_idle=1; shift ;;
    --dry-run) dry_run=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
done

if [[ -z "$swap_dir" || -z "$release_bin" || -z "$candidate_cfg" || -z "$expected_version" ]]; then
  echo "Missing required flags." >&2
  usage >&2
  exit 2
fi
if (( confirm_paused == 1 && auto_drain == 1 )); then
  echo "Refusing swap: pass either --auto-drain or --confirm-paused, not both." >&2
  exit 2
fi
if (( confirm_paused != 1 && auto_drain != 1 )); then
  echo "Refusing swap: pass --auto-drain (uses POST /admin/drain) or --confirm-paused (after manual pause)." >&2
  exit 1
fi
if [[ ! "$drain_timeout_secs" =~ ^[1-9][0-9]*$ ]]; then
  echo "Invalid --drain-timeout-secs: must be a positive integer (got '$drain_timeout_secs')." >&2
  exit 2
fi
[[ -x "$release_bin" ]] || { echo "Release binary not executable: $release_bin" >&2; exit 1; }
[[ -f "$candidate_cfg" ]] || { echo "Candidate config missing: $candidate_cfg" >&2; exit 1; }

live_cfg="$operator_dir/a2a-bridge.toml"
[[ -f "$live_cfg" ]] || { echo "Live config missing: $live_cfg" >&2; exit 1; }

# Validate candidate config with the candidate binary before touching anything.
"$release_bin" validate --config "$candidate_cfg"

# If the candidate config configures [server].admin_token_env, verify that variable is set and
# non-empty in the actual launch environment (`zsh -lic`, matching start-serve.sh) BEFORE draining
# or stopping the running service. Never print or write the token value.
cand_admin_env="$(
  python3 - "$candidate_cfg" <<'PY'
import re, sys
text = open(sys.argv[1], encoding="utf-8").read()
in_server = False
for raw in text.splitlines():
    line = raw.split("#", 1)[0].strip()
    if not line:
        continue
    if line.startswith("["):
        in_server = (line == "[server]")
        continue
    if in_server and "=" in line:
        k, v = [p.strip() for p in line.split("=", 1)]
        if k in ("admin_token_env", '"admin_token_env"', "'admin_token_env'"):
            m = re.fullmatch(r'"([^"]*)"|\'([^\']*)\'', v)
            if m:
                print(m.group(1) if m.group(1) is not None else m.group(2))
            break
PY
)"
if [[ -n "$cand_admin_env" ]]; then
  if ! zsh -lic '[[ -n "${(P)1:-}" ]]' _ "$cand_admin_env" 2>/dev/null; then
    echo "Candidate config requires [server].admin_token_env=$cand_admin_env, but that variable is unset or empty in the launch environment (zsh -lic); refusing swap before stopping operator." >&2
    exit 1
  fi
fi

mkdir -p "$swap_dir"
chmod 700 "$swap_dir"

# Fail before draining or stopping the live service if any backup destination already exists.
for db in tasks.sqlite tasks.sqlite.usage-v1.sqlite; do
  if [[ -f "$operator_dir/state/$db" && -e "$swap_dir/$db" ]]; then
    echo "Refusing to overwrite existing backup $swap_dir/$db; use a brand-new --swap-dir." >&2
    exit 1
  fi
done

# Discover live pane + shell PID + running a2a-bridge PID dynamically.
pane_info="$(tmux list-panes -t "$tmux_session" -F '#{pane_id} #{pane_pid} #{pane_current_command}')"
pane_id="${pane_info%% *}"
rest="${pane_info#* }"
shell_pid="${rest%% *}"
pane_cmd="${rest#* }"
live_pid="$(pgrep -P "$shell_pid" -x a2a-bridge || true)"

echo "Operator dir: $operator_dir"
echo "Swap dir:     $swap_dir"
echo "Pane:         $pane_id (shell_pid=$shell_pid cmd=$pane_cmd live_pid=${live_pid:-none})"
echo "Candidate:    $release_bin (version=$expected_version)"

backup_databases() {
  for db in tasks.sqlite tasks.sqlite.usage-v1.sqlite; do
    if [[ -f "$operator_dir/state/$db" ]]; then
      [[ ! -e "$swap_dir/$db" ]] || { echo "Refusing to overwrite existing backup $swap_dir/$db" >&2; exit 1; }
      sqlite3 -readonly "$operator_dir/state/$db" ".backup '$swap_dir/$db'"
      [[ "$(sqlite3 -readonly "file:$swap_dir/$db?immutable=1" 'pragma integrity_check')" == "ok" ]] || {
        echo "Backup integrity check failed for $db" >&2
        exit 1
      }
      echo "Verified backup: $db"
    fi
  done
}

check_drain() {
  local label="$1"
  curl -fsS -H "Authorization: Bearer $admin_token" "$url/metrics" > "$swap_dir/$label.metrics"
  grep -qx 'bridge_queue_depth 0' "$swap_dir/$label.metrics" || { echo "Queue not empty at $label" >&2; exit 1; }
  grep -qx 'bridge_turns_in_flight 0' "$swap_dir/$label.metrics" || { echo "Turns in flight at $label" >&2; exit 1; }

  # Prefer authoritative GET /admin/drain when supported (no 50-row ListTasks pagination limit);
  # fall back conservatively to task list on 404 for pre-drain servers.
  local drain_status
  drain_status="$(curl -sS -o "$swap_dir/$label.drain.json" -w '%{http_code}' -H "Authorization: Bearer $admin_token" "$url/admin/drain")"
  if [[ "$drain_status" == "200" ]]; then
    jq -e '(.taskStoreError == false) and (.activeAdmissions == 0) and (.inFlightSessions == 0) and (.activeWorkflows == 0) and (.activeBatches == 0) and (.workingTasks == 0)' \
      "$swap_dir/$label.drain.json" >/dev/null || {
      echo "Server not quiescent at $label: $(cat "$swap_dir/$label.drain.json")" >&2
      exit 1
    }
  elif [[ "$drain_status" == "404" ]]; then
    "$release_bin" task list --url "$url" > "$swap_dir/$label.tasks"
    [[ ! -s "$swap_dir/$label.tasks" ]] || { echo "Tasks present on legacy server at $label" >&2; exit 1; }
  else
    echo "Unexpected /admin/drain HTTP $drain_status at $label" >&2
    exit 1
  fi
}

if [[ -n "$live_pid" ]]; then
  if (( auto_drain == 1 )); then
    probe_status="$(curl -sS -o "$swap_dir/pre.drain.json" -w '%{http_code}' -H "Authorization: Bearer $admin_token" "$url/admin/drain")"
    if [[ "$probe_status" == "404" ]]; then
      echo "Live server does not support /admin/drain (HTTP 404); rerun with --confirm-paused for pre-drain servers." >&2
      exit 1
    elif [[ "$probe_status" != "200" ]]; then
      echo "Failed to probe GET /admin/drain (HTTP $probe_status); verify admin token and server health." >&2
      exit 1
    fi
  else
    check_drain pre
  fi
  curl -fsS "$url/.well-known/agent-card.json" > "$swap_dir/before-card.json"
fi

if (( dry_run == 1 )); then
  if [[ -n "$live_pid" && $auto_drain -eq 1 ]]; then
    echo "[dry-run] Verified GET /admin/drain is available: $(cat "$swap_dir/pre.drain.json")"
  fi
  echo "[dry-run] Pre-checks passed; skipping backups, stop, config swap, and restart."
  exit 0
fi

# Capture rollback copies of config, SERVICE.md, and sonnet settings before mutating state.
cp -p "$live_cfg" "$swap_dir/a2a-bridge.pre-swap.toml"
[[ -f "$operator_dir/SERVICE.md" ]] && cp -p "$operator_dir/SERVICE.md" "$swap_dir/SERVICE.pre-swap.md"
if [[ -n "$sonnet_settings" && -f "$operator_dir/sonnet-impl/settings.json" ]]; then
  cp -p "$operator_dir/sonnet-impl/settings.json" "$swap_dir/sonnet-settings.pre-swap.json"
fi

if [[ -n "$live_pid" ]]; then
  if (( auto_drain == 1 )); then
    # Phase 1: Close admission WITHOUT exiting yet so backups are verified before process stop.
    echo "Closing admission via POST $url/admin/drain (exitWhenDrained=false) ..."
    curl -fsS --connect-timeout 5 --max-time 10 -X POST -H "Authorization: Bearer $admin_token" -H 'Content-Type: application/json' \
      -d '{"exitWhenDrained":false}' "$url/admin/drain" > "$swap_dir/drain-request.json"
    jq -e '(.draining == true) and (.exitWhenDrained == false) and (.taskStoreError == false) and ((.idleSessions | type) == "number") and (.idleSessions >= 0) and ((.idleSessions | floor) == .idleSessions)' \
      "$swap_dir/drain-request.json" >/dev/null || {
      echo "Refusing auto-drain: POST /admin/drain did not confirm draining=true, exitWhenDrained=false, taskStoreError=false, and valid integer idleSessions: $(cat "$swap_dir/drain-request.json")" >&2
      exit 1
    }

    quiescent=0
    deadline=$(( SECONDS + drain_timeout_secs ))
    while true; do
      rem=$(( deadline - SECONDS ))
      (( rem > 0 )) || break
      req_timeout=$(( rem < 10 ? rem : 10 ))
      curl -fsS --connect-timeout 5 --max-time "$req_timeout" -H "Authorization: Bearer $admin_token" "$url/admin/drain" > "$swap_dir/drain-poll.json"
      jq -e '(.draining == true) and (.exitWhenDrained == false) and (.taskStoreError == false) and ((.idleSessions | type) == "number") and (.idleSessions >= 0) and ((.idleSessions | floor) == .idleSessions)' \
        "$swap_dir/drain-poll.json" >/dev/null || {
        echo "Malformed or unexpected /admin/drain state during poll (expected exitWhenDrained=false and valid idleSessions): $(cat "$swap_dir/drain-poll.json")" >&2
        exit 1
      }
      if jq -e '.drained == true' "$swap_dir/drain-poll.json" >/dev/null; then
        quiescent=1
        break
      fi
      (( SECONDS < deadline )) || break
      sleep 1
    done
    if (( quiescent != 1 )); then
      echo "Timed out after ${drain_timeout_secs}s waiting for active work to drain (PID $live_pid remains running in draining=true, exitWhenDrained=false mode): $(cat "$swap_dir/drain-poll.json" 2>/dev/null || echo unavailable)" >&2
      exit 2
    fi

    # Guard owned idle warm sessions unless explicitly authorized to drop them.
    idle_count="$(jq -er '.idleSessions' "$swap_dir/drain-poll.json")"
    if (( idle_count > 0 && allow_drop_idle != 1 )); then
      curl -sS --connect-timeout 5 --max-time 10 -H "Authorization: Bearer $admin_token" "$url/admin/sessions" > "$swap_dir/drain-idle-sessions.json" || true
      echo "Refusing to drop $idle_count idle warm session(s) (PID $live_pid remains in draining=true mode). Release them or rerun with --allow-drop-idle-sessions. Snapshot: $swap_dir/drain-idle-sessions.json" >&2
      exit 1
    fi

    # Phase 2: Capture & verify immutable SQLite backups while the server is quiescent and alive.
    backup_databases

    # Phase 3: Now request clean exit and wait for process termination.
    echo "Backups verified; requesting clean exit via POST $url/admin/drain (exitWhenDrained=true) ..."
    curl -fsS --connect-timeout 5 --max-time 10 -X POST -H "Authorization: Bearer $admin_token" -H 'Content-Type: application/json' \
      -d '{"exitWhenDrained":true}' "$url/admin/drain" > "$swap_dir/drain-exit.json"
    for (( i = 1; i <= 60; i++ )); do
      if ! kill -0 "$live_pid" 2>/dev/null && [[ "$(tmux list-panes -t "$tmux_session" -F '#{pane_current_command}')" == "zsh" ]]; then
        break
      fi
      sleep 1
    done
    if kill -0 "$live_pid" 2>/dev/null; then
      echo "Timed out waiting for drained PID $live_pid to exit (process remains in draining=true, exitWhenDrained=true mode)." >&2
      exit 2
    fi
  else
    # Legacy/manual path: verify backups BEFORE sending SIGTERM.
    backup_databases
    check_drain drained
    kill -TERM "$live_pid"
    for _ in {1..60}; do
      if ! kill -0 "$live_pid" 2>/dev/null && [[ "$(tmux list-panes -t "$tmux_session" -F '#{pane_current_command}')" == "zsh" ]]; then
        break
      fi
      sleep 1
    done
    if kill -0 "$live_pid" 2>/dev/null; then
      echo "Timed out waiting for PID $live_pid to exit" >&2
      exit 2
    fi
  fi
else
  backup_databases
fi

# Atomically place config and optional sonnet settings.
cp "$candidate_cfg" "$live_cfg.tmp"
chmod 600 "$live_cfg.tmp"
mv "$live_cfg.tmp" "$live_cfg"

if [[ -n "$sonnet_settings" ]]; then
  cp "$sonnet_settings" "$operator_dir/sonnet-impl/settings.json.tmp"
  chmod 644 "$operator_dir/sonnet-impl/settings.json.tmp"
  mv "$operator_dir/sonnet-impl/settings.json.tmp" "$operator_dir/sonnet-impl/settings.json"
fi

# Write launcher script and start inside the existing tmux pane.
cat > "$swap_dir/start-serve.sh" <<EOF
#!/bin/zsh
# Generated by tools/operator_swap.zsh for v${expected_version}
exec zsh -lic $(printf '%q' "export A2A_BRIDGE_ALLOW_FABLE=1; exec '$release_bin' serve --config '$live_cfg'")
EOF
chmod 700 "$swap_dir/start-serve.sh"

tmux send-keys -t "$pane_id" -l "'$swap_dir/start-serve.sh'"
tmux send-keys -t "$pane_id" Enter

for _ in {1..90}; do
  if curl -fsS "$url/.well-known/agent-card.json" > "$swap_dir/card.json" 2>/dev/null; then
    break
  fi
  sleep 1
done

jq -e --arg v "$expected_version" 'select(.version == $v) | {name, version}' "$swap_dir/card.json"
new_pid="$(pgrep -P "$shell_pid" -x a2a-bridge)"
ps -p "$new_pid" -o pid,command | tee "$swap_dir/process"

for db in tasks.sqlite tasks.sqlite.usage-v1.sqlite; do
  if [[ -f "$operator_dir/state/$db" ]]; then
    [[ "$(sqlite3 -readonly "$operator_dir/state/$db" 'pragma integrity_check')" == "ok" ]]
    echo "Verified live store: $db"
  fi
done

# Update local CLI symlinks.
for link in "$HOME/.local/bin/a2a-bridge" "$HOME/.local/bin/a2a-bridge-operator"; do
  ln -sfn "$release_bin" "$link"
  cmp "$link" "$release_bin"
done

# Provider-free MCP initialize + tools/list smoke in a private scratch dir.
mcp_dir="$swap_dir/mcp-check"
mkdir -p "$mcp_dir"
"$release_bin" init --agents antigravity --dir "$mcp_dir" >/dev/null
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"operator-swap","version":"1"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}' \
  | "$release_bin" mcp --config "$mcp_dir/a2a-bridge.toml" > "$swap_dir/mcp-live.json" 2> "$swap_dir/mcp-live.err"
jq -se --arg v "$expected_version" '.[0].result.serverInfo.version == $v and (.[1].result.tools | length) == 8' "$swap_dir/mcp-live.json"

shasum -a 256 "$release_bin" "$live_cfg" "$HOME/.local/bin/a2a-bridge" "$HOME/.local/bin/a2a-bridge-operator" | tee "$swap_dir/hashes"
echo "Operator swap to v${expected_version} complete (PID ${new_pid})."
