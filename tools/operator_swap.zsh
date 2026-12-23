#!/bin/zsh
# Reusable, fail-closed coordinated swap helper for the local operator a2a-bridge service.
#
# Authority boundary:
# - Requires either --auto-drain (calls POST /admin/drain to reject new turns with 503 and exit
#   cleanly once drained) or explicit --confirm-paused (for older servers without /admin/drain).
# - Runs zero billable provider prompts.
# - Verifies drain before backup and again before shutdown, verifies immutable SQLite backups,
#   swaps the binary and config atomically in the existing tmux pane, verifies Agent Card,
#   live SQLite integrity, and MCP initialize/tools/list, then updates ~/.local/bin symlinks.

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
    (--auto-drain | --confirm-paused) \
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
swap_dir=""
release_bin=""
candidate_cfg=""
expected_version=""
sonnet_settings=""
confirm_paused=0
auto_drain=0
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
if (( confirm_paused != 1 && auto_drain != 1 )); then
  echo "Refusing swap: pass --auto-drain (uses POST /admin/drain) or --confirm-paused (after manual pause)." >&2
  exit 1
fi
[[ -x "$release_bin" ]] || { echo "Release binary not executable: $release_bin" >&2; exit 1; }
[[ -f "$candidate_cfg" ]] || { echo "Candidate config missing: $candidate_cfg" >&2; exit 1; }

live_cfg="$operator_dir/a2a-bridge.toml"
[[ -f "$live_cfg" ]] || { echo "Live config missing: $live_cfg" >&2; exit 1; }

# Validate candidate config with the candidate binary before touching anything.
"$release_bin" validate --config "$candidate_cfg"

mkdir -p "$swap_dir"
chmod 700 "$swap_dir"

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

check_drain() {
  local label="$1"
  curl -fsS -H 'Authorization: Bearer local-readiness' "$url/metrics" > "$swap_dir/$label.metrics"
  grep -qx 'bridge_queue_depth 0' "$swap_dir/$label.metrics" || { echo "Queue not empty at $label" >&2; exit 1; }
  grep -qx 'bridge_turns_in_flight 0' "$swap_dir/$label.metrics" || { echo "Turns in flight at $label" >&2; exit 1; }
  curl -fsS -H 'Content-Type: application/json' -H 'A2A-Version: 1.0' \
    -d '{"jsonrpc":"2.0","id":1,"method":"ListTasks","params":{"limit":50}}' \
    "$url/" > "$swap_dir/$label.tasks.json"
  jq -e '(.error == null) and (.result.tasks | type == "array") and ([.result.tasks[] | select((.state // "" | ascii_downcase) | IN("completed","failed","canceled","interrupted") | not)] | length == 0)' \
    "$swap_dir/$label.tasks.json" >/dev/null || { echo "Active tasks found or ListTasks failed at $label" >&2; exit 1; }
  local sess_status
  sess_status="$(curl -sS -o "$swap_dir/$label.sessions.json" -w '%{http_code}' -H 'Authorization: Bearer local-readiness' "$url/admin/sessions")"
  if [[ "$sess_status" == "200" ]]; then
    jq -e '(.inFlightCount | type == "number") and .inFlightCount == 0' "$swap_dir/$label.sessions.json" >/dev/null || {
      echo "In-flight warm sessions found at $label" >&2
      exit 1
    }
  elif [[ "$sess_status" != "404" ]]; then
    echo "Unexpected /admin/sessions HTTP $sess_status at $label" >&2
    exit 1
  fi
}

if [[ -n "$live_pid" ]]; then
  if (( auto_drain != 1 )); then
    check_drain pre
  fi
  curl -fsS "$url/.well-known/agent-card.json" > "$swap_dir/before-card.json"
fi

if (( dry_run == 1 )); then
  if [[ -n "$live_pid" && $auto_drain -eq 1 ]]; then
    curl -fsS -H 'Authorization: Bearer local-readiness' "$url/admin/drain" > "$swap_dir/dry-run.drain.json"
    echo "[dry-run] Verified GET /admin/drain is available: $(cat "$swap_dir/dry-run.drain.json")"
  fi
  echo "[dry-run] Pre-checks passed; skipping backups, stop, config swap, and restart."
  exit 0
fi

# Capture rollback copies of config, SERVICE.md, sonnet settings, and live SQLite databases.
cp -p "$live_cfg" "$swap_dir/a2a-bridge.pre-swap.toml"
[[ -f "$operator_dir/SERVICE.md" ]] && cp -p "$operator_dir/SERVICE.md" "$swap_dir/SERVICE.pre-swap.md"
if [[ -n "$sonnet_settings" && -f "$operator_dir/sonnet-impl/settings.json" ]]; then
  cp -p "$operator_dir/sonnet-impl/settings.json" "$swap_dir/sonnet-settings.pre-swap.json"
fi

if [[ -n "$live_pid" ]]; then
  if (( auto_drain == 1 )); then
    echo "Requesting graceful admission drain via POST $url/admin/drain ..."
    curl -fsS -X POST -H 'Authorization: Bearer local-readiness' -H 'Content-Type: application/json' \
      -d '{"exitWhenDrained":true}' "$url/admin/drain" > "$swap_dir/drain-request.json"
    for (( i = 1; i <= drain_timeout_secs; i++ )); do
      if ! kill -0 "$live_pid" 2>/dev/null && [[ "$(tmux list-panes -t "$tmux_session" -F '#{pane_current_command}')" == "zsh" ]]; then
        break
      fi
      sleep 1
    done
    if kill -0 "$live_pid" 2>/dev/null; then
      echo "Timed out after ${drain_timeout_secs}s waiting for graceful drain of PID $live_pid" >&2
      exit 2
    fi
  else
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
fi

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

check_drain after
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
