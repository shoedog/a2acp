#!/usr/bin/env python3
"""Routine provider/ACP pin discovery, repo pin updates, candidate image builds,
host upgrades, and clean-env local verification gates.

Authority boundary:
- `check` performs read-only registry/manifest/OpenRouter queries and local CLI inspection.
  It never installs packages, starts provider sessions, sends prompts, or mutates files.
- `apply` updates pinned versions in repository files only. It never commits, tags,
  builds images, mutates host packages, or touches the running operator.
- `image-build` builds uniquely tagged candidate reader/toolchain images (refuses `latest`,
  never moves `:latest`).
- `host-upgrade` defaults to dry-run; with explicit `--apply --confirm-paused --rollback-dir <dir>`,
  verifies operator drain (metrics + empty task list), refuses to overwrite existing rollback
  archives, pre-downloads and SHA-256-verifies Kiro before mutating npm, pins global and nested
  npm packages inside one resolved prefix, and verifies exact installed versions. Never sends
  prompts or restarts serve.
- `verify-local` runs deterministic local Rust/hygiene/compatibility checks with host
  Claude auth overrides scrubbed so OAuth refusal tests do not inherit shell credentials.
"""

from __future__ import annotations

import argparse
import datetime as dt
import fcntl
import hashlib
import io
import json
import os
import re
import secrets
import shutil
import subprocess
import sys
import tempfile
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from pathlib import Path
from typing import Any

try:
    import tomllib  # Python 3.11+
except ModuleNotFoundError:  # pragma: no cover - Python 3.9/3.10 fallback
    tomllib = None  # type: ignore[assignment]

REPO_ROOT = Path(__file__).resolve().parent.parent
READER_FILE = REPO_ROOT / "deploy/containers/reader.Containerfile"
TOOLCHAIN_FILE = REPO_ROOT / "deploy/containers/toolchain.Containerfile"
READER_PINS_TEST = REPO_ROOT / "bin/a2a-bridge/tests/reader_dependency_pins.rs"
OPENCODE_CONTRACT_TEST = REPO_ROOT / "bin/a2a-bridge/tests/opencode_container_contract.rs"
SONNET_SETTINGS = REPO_ROOT / "deploy/containers/claude-sonnet-impl-settings.json"
OPUS_SETTINGS = REPO_ROOT / "deploy/containers/claude-opus-impl-settings.json"
CARGO_TOML = REPO_ROOT / "Cargo.toml"

KIRO_MANIFEST_URL = "https://prod.download.cli.kiro.dev/stable/latest/manifest.json"
NPM_REGISTRY = "https://registry.npmjs.org"
OPENROUTER_MODELS_URL = "https://openrouter.ai/api/v1/models"
DEFAULT_OPERATOR_CONFIG = (
    Path.home() / "Library/Application Support/a2a-bridge/operator/a2a-bridge.toml"
)

CLAUDE_ENV_SCRUB_KEYS = (
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_MANTLE",
)

FORBIDDEN_CANDIDATE_TAGS = frozenset({"latest", "stable", "current"})
VALID_TAG_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$")


def fetch_json(url: str) -> Any:
    req = urllib.request.Request(url, headers={"User-Agent": "a2a-bridge-provider-refresh/1.0"})
    with urllib.request.urlopen(req, timeout=30) as resp:
        return json.loads(resp.read().decode("utf-8"))


def fetch_bytes(url: str, timeout: int = 120) -> bytes:
    req = urllib.request.Request(url, headers={"User-Agent": "a2a-bridge-provider-refresh/1.0"})
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return resp.read()


def npm_latest(pkg: str) -> dict[str, Any]:
    encoded = pkg.replace("/", "%2f")
    return fetch_json(f"{NPM_REGISTRY}/{encoded}/latest")


def npm_version(pkg: str, version: str) -> dict[str, Any]:
    encoded = pkg.replace("/", "%2f")
    return fetch_json(f"{NPM_REGISTRY}/{encoded}/{version}")


def read_current_pins() -> dict[str, str]:
    text = READER_FILE.read_text(encoding="utf-8")
    patterns = {
        "claude_acp": r"@agentclientprotocol/claude-agent-acp@([0-9]+\.[0-9]+\.[0-9]+)",
        "claude_sdk": r"@anthropic-ai/claude-agent-sdk@([0-9]+\.[0-9]+\.[0-9]+)",
        "claude_code": r'claudeCodeVersion"\)" = "([0-9]+\.[0-9]+\.[0-9]+)"',
        "codex_acp": r"@agentclientprotocol/codex-acp@([0-9]+\.[0-9]+\.[0-9]+)",
        "codex_cli": r"@openai/codex@([0-9]+\.[0-9]+\.[0-9]+)",
        "opencode": r"opencode-ai@([0-9]+\.[0-9]+\.[0-9]+)",
        "kiro_version": r"ARG KIRO_CLI_VERSION=([0-9]+\.[0-9]+\.[0-9]+)",
        "kiro_amd64_sha256": r"ARG KIRO_CLI_AMD64_SHA256=([0-9a-f]{64})",
        "kiro_arm64_sha256": r"ARG KIRO_CLI_ARM64_SHA256=([0-9a-f]{64})",
    }
    out: dict[str, str] = {}
    for key, pat in patterns.items():
        m = re.search(pat, text)
        if not m:
            raise RuntimeError(f"failed to parse {key} from {READER_FILE}")
        out[key] = m.group(1)

    if SONNET_SETTINGS.exists():
        sonnet_cfg = json.loads(SONNET_SETTINGS.read_text(encoding="utf-8"))
        out["sonnet_model"] = sonnet_cfg.get("env", {}).get("ANTHROPIC_DEFAULT_SONNET_MODEL", "")
    if OPUS_SETTINGS.exists():
        opus_cfg = json.loads(OPUS_SETTINGS.read_text(encoding="utf-8"))
        out["opus_model"] = opus_cfg.get("env", {}).get("ANTHROPIC_DEFAULT_OPUS_MODEL", "")

    m_ver = re.search(r'(?m)^version\s*=\s*"([^"]+)"', CARGO_TOML.read_text(encoding="utf-8"))
    if m_ver:
        out["bridge_version"] = m_ver.group(1)
    return out


def _strip_toml_comment(line: str) -> str:
    in_single = False
    in_double = False
    escaped = False
    for idx, ch in enumerate(line):
        if in_double:
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == '"':
                in_double = False
        elif in_single:
            if ch == "'":
                in_single = False
        else:
            if ch == '"':
                in_double = True
            elif ch == "'":
                in_single = True
            elif ch == "#":
                return line[:idx]
    return line


def _parse_toml_string(token: str) -> str | None:
    token = token.strip()
    if len(token) >= 2 and token[0] == '"' and token[-1] == '"':
        try:
            return json.loads(token)
        except json.JSONDecodeError:
            return token[1:-1]
    if len(token) >= 2 and token[0] == "'" and token[-1] == "'":
        return token[1:-1]
    return None


def _parse_toml_string_array(raw: str) -> list[str]:
    items: list[str] = []
    i = 0
    n = len(raw)
    while i < n:
        ch = raw[i]
        if ch in '"\'':
            quote = ch
            start = i
            i += 1
            escaped = False
            while i < n:
                c = raw[i]
                if quote == '"' and escaped:
                    escaped = False
                elif quote == '"' and c == "\\":
                    escaped = True
                elif c == quote:
                    i += 1
                    break
                i += 1
            val = _parse_toml_string(raw[start:i])
            if val is not None:
                items.append(val)
        else:
            i += 1
    return items


def _has_unquoted_close_bracket(text: str) -> bool:
    in_double = False
    in_single = False
    escaped = False
    for ch in text:
        if in_double:
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == '"':
                in_double = False
        elif in_single:
            if ch == "'":
                in_single = False
        else:
            if ch == '"':
                in_double = True
            elif ch == "'":
                in_single = True
            elif ch == "]":
                return True
    return False


def _fallback_parse_agents_toml(text: str) -> list[dict[str, Any]]:
    """Minimal TOML reader for [[agents]] tables when stdlib tomllib is unavailable (<3.11)."""
    agents: list[dict[str, Any]] = []
    current: dict[str, Any] | None = None
    in_agent_table = False
    pending_key: str | None = None
    pending_buf: list[str] = []

    for raw_line in text.splitlines():
        line = _strip_toml_comment(raw_line).strip()
        if not line:
            continue
        if pending_key is not None:
            pending_buf.append(line)
            joined = " ".join(pending_buf)
            if _has_unquoted_close_bracket(line):
                assert current is not None
                current[pending_key] = _parse_toml_string_array(joined)
                pending_key = None
                pending_buf = []
            continue
        if line.startswith("[[") and line.endswith("]]"):
            header = line[2:-2].strip()
            if header == "agents":
                current = {}
                agents.append(current)
                in_agent_table = True
            else:
                in_agent_table = False
            continue
        if line.startswith("[") and line.endswith("]"):
            in_agent_table = False
            continue
        if not in_agent_table or current is None or "=" not in line:
            continue
        key, val = line.split("=", 1)
        key = key.strip()
        unquoted_key = _parse_toml_string(key)
        if unquoted_key is not None:
            key = unquoted_key
        val = val.strip()
        if val.startswith("["):
            if _has_unquoted_close_bracket(val):
                current[key] = _parse_toml_string_array(val)
            else:
                pending_key = key
                pending_buf = [val]
        else:
            parsed = _parse_toml_string(val)
            if parsed is not None:
                current[key] = parsed
    return agents


def _is_openrouter_base_url(base_url: str) -> bool:
    try:
        host = (urllib.parse.urlparse(base_url).hostname or "").lower()
    except ValueError:
        return False
    return host == "openrouter.ai" or host.endswith(".openrouter.ai")


def parse_openrouter_models_from_text(text: str) -> list[str]:
    if tomllib is not None:
        parsed = tomllib.loads(text)
        agents = parsed.get("agents", [])
    else:
        agents = _fallback_parse_agents_toml(text)

    models: list[str] = []
    seen: set[str] = set()
    for agent in agents:
        if not isinstance(agent, dict):
            continue
        base_url = str(agent.get("base_url") or "")
        if agent.get("kind") != "api" or not _is_openrouter_base_url(base_url):
            continue
        primary = agent.get("model")
        if isinstance(primary, str) and primary and primary not in seen:
            seen.add(primary)
            models.append(primary)
        fallbacks = agent.get("fallback_models") or []
        if isinstance(fallbacks, list):
            for fb in fallbacks:
                if isinstance(fb, str) and fb and fb not in seen:
                    seen.add(fb)
                    models.append(fb)
    return models


def parse_openrouter_models_from_config(cfg_path: Path) -> list[str]:
    if not cfg_path.is_file():
        return []
    return parse_openrouter_models_from_text(cfg_path.read_text(encoding="utf-8"))


def check_openrouter_fallbacks(cfg_path: Path) -> dict[str, Any]:
    configured = parse_openrouter_models_from_config(cfg_path)
    if not configured:
        return {"config_path": str(cfg_path), "configured": [], "results": [], "drift": False}

    try:
        catalog = fetch_json(OPENROUTER_MODELS_URL).get("data", [])
    except Exception as exc:  # noqa: BLE001
        return {
            "config_path": str(cfg_path),
            "configured": configured,
            "results": [],
            "drift": False,
            "error": str(exc),
        }

    by_id = {m["id"]: m for m in catalog if "id" in m}
    results = []
    drift = False
    for mid in configured:
        entry = by_id.get(mid)
        if not entry:
            results.append({"id": mid, "status": "MISSING"})
            drift = True
            continue
        pricing = entry.get("pricing") or {}
        free = pricing.get("prompt") == "0" and pricing.get("completion") == "0"
        tools = "tools" in (entry.get("supported_parameters") or [])
        ok = free and tools
        if not ok:
            drift = True
        results.append(
            {
                "id": mid,
                "status": "ok" if ok else "DRIFT",
                "free": free,
                "tools": tools,
            }
        )

    candidates = [
        m["id"]
        for m in catalog
        if (m.get("pricing") or {}).get("prompt") == "0"
        and (m.get("pricing") or {}).get("completion") == "0"
        and "tools" in (m.get("supported_parameters") or [])
        and not m["id"].startswith("~")
    ][:10]
    return {
        "config_path": str(cfg_path),
        "configured": configured,
        "results": results,
        "drift": drift,
        "sample_free_tools_candidates": candidates,
    }


def fetch_kiro_manifest() -> tuple[str, dict[str, str]]:
    kiro = fetch_json(KIRO_MANIFEST_URL)
    kiro_ver = kiro["version"]
    kiro_hashes: dict[str, str] = {}
    for pkg in kiro.get("packages", []):
        dl = pkg.get("download", "")
        if dl.endswith("kirocli-x86_64-linux-musl.zip"):
            kiro_hashes["amd64_musl_zip"] = pkg["sha256"]
        elif dl.endswith("kirocli-aarch64-linux-musl.zip"):
            kiro_hashes["arm64_musl_zip"] = pkg["sha256"]
        elif dl.endswith("kirocli-universal-darwin.zip"):
            kiro_hashes["darwin_zip"] = pkg["sha256"]

    for req_key in ("amd64_musl_zip", "arm64_musl_zip", "darwin_zip"):
        if req_key not in kiro_hashes:
            raise RuntimeError(f"Kiro manifest {kiro_ver} missing {req_key}")
    return kiro_ver, kiro_hashes


def discover_upstream() -> dict[str, Any]:
    claude_acp = npm_latest("@agentclientprotocol/claude-agent-acp")
    declared_sdk = claude_acp.get("dependencies", {}).get("@anthropic-ai/claude-agent-sdk")
    if not declared_sdk or not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", declared_sdk):
        raise RuntimeError(f"expected exact Claude Agent SDK pin, got {declared_sdk!r}")
    claude_sdk = npm_version("@anthropic-ai/claude-agent-sdk", declared_sdk)
    claude_code = claude_sdk.get("claudeCodeVersion")
    if not claude_code:
        raise RuntimeError(f"missing claudeCodeVersion on @anthropic-ai/claude-agent-sdk@{declared_sdk}")

    codex_acp = npm_latest("@agentclientprotocol/codex-acp")
    codex_cli = npm_latest("@openai/codex")
    opencode = npm_latest("opencode-ai")
    kiro_ver, kiro_hashes = fetch_kiro_manifest()

    local_clis: dict[str, str] = {}
    for name, argv in (
        ("agy", ["agy", "--version"]),
        ("claude", ["claude", "--version"]),
        ("kiro-cli", ["kiro-cli", "--version"]),
        ("codex", ["codex", "--version"]),
        ("opencode", ["opencode", "--version"]),
    ):
        if shutil.which(argv[0]):
            res = subprocess.run(argv, capture_output=True, text=True, timeout=10)
            local_clis[name] = (
                (res.stdout.strip() or res.stderr.strip()).splitlines()[0]
                if (res.stdout or res.stderr)
                else ""
            )
        else:
            local_clis[name] = "not-on-PATH"

    return {
        "claude_acp": claude_acp["version"],
        "claude_sdk": declared_sdk,
        "claude_code": claude_code,
        "codex_acp": codex_acp["version"],
        "codex_declared_range": codex_acp.get("dependencies", {}).get("@openai/codex", ""),
        "codex_cli": codex_cli["version"],
        "opencode": opencode["version"],
        "kiro_version": kiro_ver,
        "kiro_amd64_sha256": kiro_hashes["amd64_musl_zip"],
        "kiro_arm64_sha256": kiro_hashes["arm64_musl_zip"],
        "kiro_darwin_sha256": kiro_hashes["darwin_zip"],
        "local_clis": local_clis,
    }


def cmd_check(args: argparse.Namespace) -> int:
    current = read_current_pins()
    upstream = discover_upstream()
    openrouter = None
    if not args.skip_openrouter:
        if args.operator_config:
            cfg_path = Path(args.operator_config).expanduser()
            if not cfg_path.is_file():
                raise RuntimeError(f"explicit --operator-config path not found: {cfg_path}")
            openrouter = check_openrouter_fallbacks(cfg_path)
        elif DEFAULT_OPERATOR_CONFIG.is_file():
            openrouter = check_openrouter_fallbacks(DEFAULT_OPERATOR_CONFIG)

    rows = [
        ("claude_acp", current["claude_acp"], upstream["claude_acp"]),
        ("claude_sdk", current["claude_sdk"], upstream["claude_sdk"]),
        ("claude_code", current["claude_code"], upstream["claude_code"]),
        ("codex_acp", current["codex_acp"], upstream["codex_acp"]),
        ("codex_cli", current["codex_cli"], upstream["codex_cli"]),
        ("opencode", current["opencode"], upstream["opencode"]),
        ("kiro_version", current["kiro_version"], upstream["kiro_version"]),
    ]
    if args.json:
        payload: dict[str, Any] = {"current": current, "upstream": upstream}
        if openrouter is not None:
            payload["openrouter"] = openrouter
        print(json.dumps(payload, indent=2))
        return 0

    print(f"Bridge version: {current.get('bridge_version', 'unknown')}")
    print(f"Claude pins:    opus={current.get('opus_model', 'unset')}  sonnet={current.get('sonnet_model', 'unset')}")
    print()
    print(f"{'Component':<14} {'Pinned':<12} {'Upstream':<12} {'Status'}")
    print("-" * 52)
    for label, pinned, latest in rows:
        status = "up-to-date" if pinned == latest else "UPDATE AVAILABLE"
        print(f"{label:<14} {pinned:<12} {latest:<12} {status}")
    print()
    print(f"Codex ACP declared @openai/codex range: {upstream['codex_declared_range']}")
    print(f"Kiro amd64 musl sha256:  {upstream['kiro_amd64_sha256']}")
    print(f"Kiro arm64 musl sha256:  {upstream['kiro_arm64_sha256']}")
    print(f"Kiro darwin zip sha256:  {upstream['kiro_darwin_sha256']}")
    print()
    print("Local host CLIs on PATH:")
    for name, ver in upstream["local_clis"].items():
        print(f"  {name:<10} {ver}")
    if openrouter is not None:
        print()
        if openrouter.get("error"):
            print(f"OpenRouter free+tools check ({openrouter['config_path']}): UNAVAILABLE ({openrouter['error']})")
        elif openrouter["results"]:
            print(f"OpenRouter free+tools check ({openrouter['config_path']}):")
            for item in openrouter["results"]:
                extra = "" if item["status"] == "MISSING" else f" (free={item['free']} tools={item['tools']})"
                print(f"  {item['status']:<7} {item['id']}{extra}")
            if openrouter["drift"]:
                print("  Suggested free+tools candidates:", ", ".join(openrouter["sample_free_tools_candidates"][:5]))
    return 0


def replace_exact(text: str, old: str, new: str, path: Path) -> str:
    if old == new:
        return text
    if old not in text:
        raise RuntimeError(f"expected {old!r} in {path}")
    return text.replace(old, new)


def cmd_apply(args: argparse.Namespace) -> int:
    current = read_current_pins()
    upstream = discover_upstream()

    replacements = [
        (current["claude_acp"], upstream["claude_acp"]),
        (current["claude_sdk"], upstream["claude_sdk"]),
        (current["claude_code"], upstream["claude_code"]),
        (current["codex_acp"], upstream["codex_acp"]),
        (current["codex_cli"], upstream["codex_cli"]),
        (current["opencode"], upstream["opencode"]),
        (current["kiro_version"], upstream["kiro_version"]),
        (current["kiro_amd64_sha256"], upstream["kiro_amd64_sha256"]),
        (current["kiro_arm64_sha256"], upstream["kiro_arm64_sha256"]),
    ]

    targets: list[tuple[Path, str, str]] = []
    for path in (READER_FILE, READER_PINS_TEST):
        orig = path.read_text(encoding="utf-8")
        updated = orig
        for old, new in replacements:
            updated = replace_exact(updated, old, new, path)
        targets.append((path, orig, updated))

    if current["opencode"] != upstream["opencode"]:
        orig = OPENCODE_CONTRACT_TEST.read_text(encoding="utf-8")
        updated = replace_exact(orig, current["opencode"], upstream["opencode"], OPENCODE_CONTRACT_TEST)
        targets.append((OPENCODE_CONTRACT_TEST, orig, updated))

    if args.sonnet_model and SONNET_SETTINGS.exists():
        orig = SONNET_SETTINGS.read_text(encoding="utf-8")
        updated = replace_exact(orig, current["sonnet_model"], args.sonnet_model, SONNET_SETTINGS)
        targets.append((SONNET_SETTINGS, orig, updated))
        test_orig = targets[1][2]
        test_updated = replace_exact(test_orig, current["sonnet_model"], args.sonnet_model, READER_PINS_TEST)
        targets[1] = (READER_PINS_TEST, targets[1][1], test_updated)

    if args.opus_model and OPUS_SETTINGS.exists():
        orig = OPUS_SETTINGS.read_text(encoding="utf-8")
        updated = replace_exact(orig, current["opus_model"], args.opus_model, OPUS_SETTINGS)
        targets.append((OPUS_SETTINGS, orig, updated))
        test_orig = targets[1][2]
        test_updated = replace_exact(test_orig, current["opus_model"], args.opus_model, READER_PINS_TEST)
        targets[1] = (READER_PINS_TEST, targets[1][1], test_updated)

    if args.bridge_version and args.bridge_version != current.get("bridge_version"):
        orig = CARGO_TOML.read_text(encoding="utf-8")
        updated = replace_exact(
            orig,
            f'version = "{current["bridge_version"]}"',
            f'version = "{args.bridge_version}"',
            CARGO_TOML,
        )
        targets.append((CARGO_TOML, orig, updated))

    changed = [(p, o, u) for p, o, u in targets if o != u]
    if not changed:
        print("All checked pins are already up to date.")
        return 0

    for path, _, updated in changed:
        rel = path.relative_to(REPO_ROOT)
        if args.dry_run:
            print(f"[dry-run] would update {rel}")
        else:
            path.write_text(updated, encoding="utf-8")
            print(f"updated {rel}")

    if args.bridge_version and not args.dry_run and args.bridge_version != current.get("bridge_version"):
        subprocess.run(
            ["cargo", "update", "--workspace", "--offline"],
            cwd=REPO_ROOT,
            check=True,
        )
        print("updated Cargo.lock (workspace versions only)")

    print()
    print("Next manual updates before PR:")
    print("  1. Update CHANGELOG.md and docs/compatibility.md with observed catalogs and image IDs.")
    print("  2. Update docs/onboarding.md and examples/*.toml comments if versions/models changed.")
    print("  3. Run tools/provider_refresh.py image-build --apply.")
    print("  4. Run tools/provider_refresh.py verify-local.")
    return 0


def validate_candidate_tag_suffix(tag_suffix: str) -> str:
    if not tag_suffix or tag_suffix.lower() in FORBIDDEN_CANDIDATE_TAGS:
        raise RuntimeError(
            f"refusing forbidden mutable tag suffix {tag_suffix!r}; candidate builds never target :latest"
        )
    if not VALID_TAG_RE.fullmatch(tag_suffix):
        raise RuntimeError(f"invalid candidate tag suffix: {tag_suffix!r}")
    return tag_suffix


def cmd_image_build(args: argparse.Namespace) -> int:
    default_suffix = (
        f"refresh-{dt.datetime.now(dt.timezone.utc).strftime('%Y%m%d-%H%M%SZ')}-{secrets.token_hex(3)}"
    )
    tag_suffix = validate_candidate_tag_suffix(args.tag_suffix or default_suffix)
    reader_tag = f"a2a-agent-reader:{tag_suffix}"
    toolchain_tag = f"a2a-toolchain:{tag_suffix}"
    reader_cmd = [
        "docker",
        "build",
        "-t",
        reader_tag,
        "-f",
        str(READER_FILE),
        str(READER_FILE.parent),
    ]
    toolchain_cmd = [
        "docker",
        "build",
        "--build-arg",
        f"READER_IMAGE={reader_tag}",
        "-t",
        toolchain_tag,
        "-f",
        str(TOOLCHAIN_FILE),
        str(REPO_ROOT),
    ]
    if not args.apply:
        print("[dry-run] pass --apply to build candidate images (never touches :latest):")
        print("  +", " ".join(reader_cmd))
        print("  +", " ".join(toolchain_cmd))
        return 0

    lock_key = hashlib.sha256(
        f"{os.environ.get('DOCKER_HOST', '')}\0{os.environ.get('DOCKER_CONTEXT', '')}\0{tag_suffix}".encode(
            "utf-8"
        )
    ).hexdigest()[:16]
    lock_path = Path(tempfile.gettempdir()) / f"a2a-bridge-image-build-{lock_key}.lock"
    with lock_path.open("a+", encoding="utf-8") as lock_file:
        try:
            fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as exc:
            raise RuntimeError(
                f"another candidate build is already holding tag suffix {tag_suffix!r}"
            ) from exc

        for existing_tag in (reader_tag, toolchain_tag):
            probe = subprocess.run(
                ["docker", "image", "inspect", existing_tag],
                capture_output=True,
                text=True,
            )
            if probe.returncode == 0:
                raise RuntimeError(
                    f"refusing to overwrite existing candidate tag {existing_tag}; pass a unique --tag-suffix"
                )
            stderr_lower = (probe.stderr or "").lower()
            if "no such image" not in stderr_lower and "no such object" not in stderr_lower:
                raise RuntimeError(
                    f"docker image inspect failed while checking {existing_tag}: {(probe.stderr or '').strip()}"
                )

        subprocess.run(reader_cmd, cwd=REPO_ROOT, check=True)
        before = subprocess.check_output(
            ["docker", "image", "inspect", reader_tag, "--format", "{{.Id}}"],
            text=True,
        ).strip()
        subprocess.run(toolchain_cmd, cwd=REPO_ROOT, check=True)
        after = subprocess.check_output(
            ["docker", "image", "inspect", reader_tag, "--format", "{{.Id}}"],
            text=True,
        ).strip()
        if before != after:
            raise RuntimeError(f"reader tag {reader_tag} drifted during toolchain build: {before} != {after}")

        tc_id = subprocess.check_output(
            ["docker", "image", "inspect", toolchain_tag, "--format", "{{.Id}}"],
            text=True,
        ).strip()
        summary = subprocess.check_output(
            [
                "docker",
                "image",
                "inspect",
                reader_tag,
                toolchain_tag,
                "--format",
                "{{.RepoTags}} {{.Id}} {{json .Config.Labels}}",
            ],
            text=True,
        )
    print(summary.strip())
    print(f"READER_TAG={reader_tag}")
    print(f"READER_IMAGE_ID={before}")
    print(f"TOOLCHAIN_TAG={toolchain_tag}")
    print(f"TOOLCHAIN_IMAGE_ID={tc_id}")
    return 0


TERMINAL_TASK_STATES = frozenset({"completed", "failed", "canceled", "interrupted"})


def check_operator_drained(operator_url: str) -> None:
    base_url = operator_url.rstrip("/")
    admin_token = os.environ.get("A2A_BRIDGE_ADMIN_TOKEN") or "local-readiness"
    req = urllib.request.Request(
        f"{base_url}/metrics",
        headers={"Authorization": f"Bearer {admin_token}"},
    )
    with urllib.request.urlopen(req, timeout=10) as resp:
        metrics = resp.read().decode("utf-8")
    metric_lines = {line.strip() for line in metrics.splitlines()}
    if "bridge_queue_depth 0" not in metric_lines or "bridge_turns_in_flight 0" not in metric_lines:
        raise RuntimeError(
            "operator metrics show active turns or queued work; drain before upgrading host CLIs"
        )

    rpc_body = json.dumps(
        {"jsonrpc": "2.0", "id": 1, "method": "ListTasks", "params": {"limit": 50}}
    ).encode("utf-8")
    rpc_req = urllib.request.Request(
        f"{base_url}/",
        data=rpc_body,
        headers={
            "Content-Type": "application/json",
            "A2A-Version": "1.0",
        },
        method="POST",
    )
    with urllib.request.urlopen(rpc_req, timeout=10) as resp:
        rpc_payload = json.loads(resp.read().decode("utf-8"))
    if not isinstance(rpc_payload, dict):
        raise RuntimeError("operator ListTasks RPC returned non-object payload")
    if "error" in rpc_payload and rpc_payload["error"] is not None:
        raise RuntimeError(f"operator ListTasks RPC returned error: {rpc_payload['error']}")
    result = rpc_payload.get("result")
    tasks = result.get("tasks") if isinstance(result, dict) else None
    if not isinstance(tasks, list):
        raise RuntimeError("operator ListTasks RPC response missing result.tasks array")

    active_tasks: list[str] = []
    for task in tasks:
        if not isinstance(task, dict):
            active_tasks.append(repr(task))
            continue
        state = str(task.get("state") or "").lower()
        if state not in TERMINAL_TASK_STATES:
            active_tasks.append(f"{task.get('id', '?')}\t{state or '?'}\t{task.get('workflow', '?')}")
    if active_tasks:
        raise RuntimeError(
            "operator reports active/pending tasks; drain before upgrading host CLIs:\n"
            + "\n".join(active_tasks)
        )

    # Probe GET /admin/sessions when supported (degrade cleanly on 404 for older servers).
    sess_req = urllib.request.Request(
        f"{base_url}/admin/sessions",
        headers={"Authorization": f"Bearer {admin_token}"},
    )
    try:
        with urllib.request.urlopen(sess_req, timeout=10) as resp:
            sess_payload = json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        if exc.code == 404:
            return
        raise
    in_flight = sess_payload.get("inFlightCount") if isinstance(sess_payload, dict) else None
    if isinstance(in_flight, bool) or not isinstance(in_flight, int):
        raise RuntimeError("operator /admin/sessions returned malformed payload")
    if in_flight != 0:
        raise RuntimeError(
            f"operator reports {in_flight} in-flight warm session(s); drain before upgrading host CLIs"
        )


def cmd_host_upgrade(args: argparse.Namespace) -> int:
    pins = read_current_pins()
    kiro_manifest_ver, kiro_hashes = fetch_kiro_manifest()
    if kiro_manifest_ver != pins["kiro_version"]:
        raise RuntimeError(
            f"Kiro stable manifest version ({kiro_manifest_ver}) differs from repo pin ({pins['kiro_version']}); "
            "run `apply` first or verify the manifest pin explicitly."
        )
    darwin_sha256 = kiro_hashes["darwin_zip"]
    node_prefix = Path(args.node_prefix).expanduser().resolve()

    plan = [
        f"Claude ACP:  @agentclientprotocol/claude-agent-acp@{pins['claude_acp']} + SDK @{pins['claude_sdk']} (CC {pins['claude_code']})",
        f"Codex ACP:   @agentclientprotocol/codex-acp@{pins['codex_acp']} + nested & global @openai/codex@{pins['codex_cli']}",
        f"OpenCode:    opencode-ai@{pins['opencode']}",
        f"Kiro CLI:    kiro-cli {pins['kiro_version']} (darwin zip sha256={darwin_sha256})",
        f"Node prefix: {node_prefix}",
    ]
    if not args.apply:
        print("[dry-run] pass --apply --confirm-paused --rollback-dir <new-dir> to execute host provider upgrade:")
        for line in plan:
            print(" ", line)
        return 0

    if not args.confirm_paused:
        raise RuntimeError(
            "refusing host upgrade: --confirm-paused is required after operator confirms submissions "
            "are paused and no warm contexts or detached tasks are owned (SERVICE.md)"
        )
    if not args.rollback_dir:
        raise RuntimeError("--rollback-dir is required with --apply")
    rollback_dir = Path(args.rollback_dir).expanduser()
    if os.path.lexists(rollback_dir):
        raise RuntimeError(
            f"refusing to reuse or overwrite existing rollback path {rollback_dir}; "
            "pass a brand-new rollback directory path"
        )

    # Pre-download, SHA-256-verify, and inspect Kiro archive BEFORE mutating any host state.
    kiro_url = f"https://prod.download.cli.kiro.dev/stable/{pins['kiro_version']}/kirocli-universal-darwin.zip"
    kiro_zip_bytes = fetch_bytes(kiro_url, timeout=120)
    kiro_digest = hashlib.sha256(kiro_zip_bytes).hexdigest()
    if kiro_digest != darwin_sha256:
        raise RuntimeError(f"Kiro darwin archive digest mismatch: {kiro_digest} != {darwin_sha256}")
    with zipfile.ZipFile(io.BytesIO(kiro_zip_bytes)) as zf:
        if "kirocli/install.sh" not in zf.namelist():
            raise RuntimeError("Kiro darwin archive missing expected kirocli/install.sh installer")

    # Verify live operator drain right before the first host mutation.
    check_operator_drained(args.operator_url)

    # Atomically claim a brand-new mode-0700 rollback directory so concurrent runs cannot clobber backups.
    rollback_dir.parent.mkdir(parents=True, exist_ok=True)
    try:
        os.mkdir(rollback_dir, 0o700)
    except FileExistsError as exc:
        raise RuntimeError(
            f"refusing to overwrite existing rollback directory {rollback_dir}; "
            "pass a brand-new rollback directory path"
        ) from exc
    os.chmod(rollback_dir, 0o700)
    prev_tar = rollback_dir / "prev-node-modules.tgz"
    prev_kiro = rollback_dir / "kiro-cli.prev"

    env = os.environ.copy()
    # Scrub npm prefix overrides so global npm install cannot target a different prefix than rollback/verify.
    for key in list(env):
        if key.lower() == "npm_config_prefix":
            env.pop(key, None)
    env["PATH"] = f"{node_prefix / 'bin'}:{Path.home() / '.local/bin'}:{env.get('PATH', '')}"

    # 1. Archive prior host npm trees & kiro-cli for rollback.
    subprocess.run(
        [
            "tar",
            "-czf",
            str(prev_tar),
            "-C",
            str(node_prefix / "lib/node_modules"),
            "./@agentclientprotocol/claude-agent-acp",
            "./@agentclientprotocol/codex-acp",
            "./@openai/codex",
            "./opencode-ai",
        ],
        check=True,
    )
    kiro_bin = Path.home() / ".local/bin/kiro-cli"
    if kiro_bin.is_file():
        shutil.copy2(kiro_bin, prev_kiro)

    try:
        # 2. Install exact pinned global + nested npm packages inside the single resolved node_prefix.
        subprocess.run(
            [
                "npm",
                "install",
                "-g",
                "--prefix",
                str(node_prefix),
                f"@agentclientprotocol/claude-agent-acp@{pins['claude_acp']}",
                f"@agentclientprotocol/codex-acp@{pins['codex_acp']}",
                f"@openai/codex@{pins['codex_cli']}",
                f"opencode-ai@{pins['opencode']}",
            ],
            env=env,
            check=True,
        )
        subprocess.run(
            [
                "npm",
                "install",
                "--prefix",
                str(node_prefix / "lib/node_modules/@agentclientprotocol/claude-agent-acp"),
                "--omit=dev",
                "--no-save",
                "--package-lock=false",
                f"@anthropic-ai/claude-agent-sdk@{pins['claude_sdk']}",
            ],
            env=env,
            check=True,
        )
        subprocess.run(
            [
                "npm",
                "install",
                "--prefix",
                str(node_prefix / "lib/node_modules/@agentclientprotocol/codex-acp"),
                "--omit=dev",
                "--no-save",
                "--package-lock=false",
                f"@openai/codex@{pins['codex_cli']}",
            ],
            env=env,
            check=True,
        )
        opencode_bin = str(node_prefix / "bin/opencode")
        if subprocess.run([opencode_bin, "--version"], env=env, capture_output=True).returncode != 0:
            subprocess.run(
                ["node", str(node_prefix / "lib/node_modules/opencode-ai/postinstall.mjs")],
                env=env,
                check=True,
            )

        # 3. Verify exact installed npm versions inside node_prefix.
        nm = node_prefix / "lib/node_modules"
        checks = [
            (nm / "@agentclientprotocol/claude-agent-acp/package.json", "version", pins["claude_acp"]),
            (
                nm / "@agentclientprotocol/claude-agent-acp/node_modules/@anthropic-ai/claude-agent-sdk/package.json",
                "version",
                pins["claude_sdk"],
            ),
            (
                nm / "@agentclientprotocol/claude-agent-acp/node_modules/@anthropic-ai/claude-agent-sdk/package.json",
                "claudeCodeVersion",
                pins["claude_code"],
            ),
            (nm / "@agentclientprotocol/codex-acp/package.json", "version", pins["codex_acp"]),
            (
                nm / "@agentclientprotocol/codex-acp/node_modules/@openai/codex/package.json",
                "version",
                pins["codex_cli"],
            ),
            (nm / "@openai/codex/package.json", "version", pins["codex_cli"]),
        ]
        for pkg_json, field, expected in checks:
            got = json.loads(pkg_json.read_text(encoding="utf-8")).get(field)
            if got != expected:
                raise RuntimeError(f"host mismatch in {pkg_json}: {field}={got!r}, expected {expected!r}")
        oc_got = subprocess.check_output([opencode_bin, "--version"], env=env, text=True).strip()
        if oc_got != pins["opencode"]:
            raise RuntimeError(f"host opencode mismatch: {oc_got!r} != {pins['opencode']!r}")

        # 4. Install pre-verified macOS kiro-cli archive.
        with tempfile.TemporaryDirectory(prefix="kiro-upgrade-") as tmp:
            zip_path = Path(tmp) / "kirocli.zip"
            zip_path.write_bytes(kiro_zip_bytes)
            subprocess.run(["unzip", "-q", str(zip_path), "-d", tmp], check=True)
            subprocess.run([str(Path(tmp) / "kirocli/install.sh"), "--no-modify-path"], env=env, check=True)

        kiro_got = subprocess.check_output([str(kiro_bin), "--version"], env=env, text=True).strip()
        if kiro_got != f"kiro-cli {pins['kiro_version']}":
            raise RuntimeError(f"host kiro-cli mismatch: {kiro_got!r} != 'kiro-cli {pins['kiro_version']}'")
    except Exception:
        print(
            f"Host upgrade failed; rollback archives preserved at {prev_tar} and {prev_kiro}",
            file=sys.stderr,
        )
        raise

    print("Host provider upgrade complete and verified. Rollback archive:", rollback_dir)
    return 0


def cmd_verify_local(args: argparse.Namespace) -> int:
    env = os.environ.copy()
    for key in CLAUDE_ENV_SCRUB_KEYS:
        env.pop(key, None)
    env["CARGO_INCREMENTAL"] = "0"

    steps = [
        ["cargo", "fmt", "--all", "--", "--check"],
        ["cargo", "clippy", "--workspace", "--all-targets", "--", "-D", "warnings"],
        ["cargo", "deny", "check"],
        ["cargo", "run", "--locked", "-p", "a2a-bridge", "--", "validate", "--repo-hygiene"],
        [
            "cargo",
            "run",
            "--locked",
            "-p",
            "a2a-bridge",
            "--",
            "compatibility",
            "validate",
            "--manifest",
            "compatibility/manifest.toml",
        ],
        [
            "cargo",
            "run",
            "--locked",
            "-p",
            "a2a-bridge",
            "--",
            "compatibility",
            "validate",
            "--recipes",
            "compatibility/floating-current.toml",
        ],
    ]
    if not args.fast:
        if shutil.which("cargo-nextest"):
            steps.append(
                [
                    "cargo",
                    "nextest",
                    "run",
                    "--workspace",
                    "--locked",
                    "--no-fail-fast",
                    "--hide-progress-bar",
                    "--status-level",
                    "fail",
                    "--final-status-level",
                    "fail",
                    "--failure-output",
                    "immediate-final",
                ]
            )
            steps.append(["cargo", "test", "--workspace", "--doc", "--locked"])
        else:
            steps.append(["cargo", "test", "--workspace", "--locked", "--no-fail-fast"])
    else:
        steps.append(
            [
                "cargo",
                "test",
                "--locked",
                "-p",
                "a2a-bridge",
                "--test",
                "reader_dependency_pins",
                "--test",
                "opencode_container_contract",
                "--test",
                "toolchain_dependency_pins",
            ]
        )

    for cmd in steps:
        print(f"+ {' '.join(cmd)}", flush=True)
        subprocess.run(cmd, cwd=REPO_ROOT, env=env, check=True)
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_check = sub.add_parser("check", help="Discover latest upstream provider/ACP pins and diff against repo.")
    p_check.add_argument("--json", action="store_true", help="Emit machine-readable JSON.")
    p_check.add_argument("--operator-config", help="Operator TOML path for OpenRouter free+tools drift check.")
    p_check.add_argument("--skip-openrouter", action="store_true", help="Skip OpenRouter API fallback drift check.")
    p_check.set_defaults(func=cmd_check)

    p_apply = sub.add_parser("apply", help="Apply discovered provider/ACP pins to repo files.")
    p_apply.add_argument("--opus-model", help="Set ANTHROPIC_DEFAULT_OPUS_MODEL pin (e.g. claude-opus-5-6).")
    p_apply.add_argument("--sonnet-model", help="Set ANTHROPIC_DEFAULT_SONNET_MODEL pin (e.g. claude-sonnet-5-6).")
    p_apply.add_argument("--bridge-version", help="Bump [workspace.package].version and Cargo.lock workspace entries.")
    p_apply.add_argument("--dry-run", action="store_true", help="Preview files that would change.")
    p_apply.set_defaults(func=cmd_apply)

    p_img = sub.add_parser("image-build", help="Build uniquely tagged reader + toolchain candidate images.")
    p_img.add_argument(
        "--tag-suffix",
        help="Unique candidate tag suffix (default: refresh-YYYYMMDD-HHMMSSZ-<hex>; refuses latest).",
    )
    p_img.add_argument("--apply", action="store_true", help="Execute docker builds (dry-run without this flag).")
    p_img.set_defaults(func=cmd_image_build)

    p_host = sub.add_parser("host-upgrade", help="Upgrade host npm ACP adapters/CLIs and macOS kiro-cli to repo pins.")
    p_host.add_argument("--apply", action="store_true", help="Execute host upgrades (dry-run without this flag).")
    p_host.add_argument(
        "--confirm-paused",
        action="store_true",
        help="Required with --apply after operator confirms submissions are paused and no warm contexts/tasks are owned.",
    )
    p_host.add_argument("--rollback-dir", help="New private directory for rollback npm archive and kiro-cli backup.")
    p_host.add_argument(
        "--node-prefix",
        default="~/.local/share/mise/installs/node/lts",
        help="Host Node prefix (default: ~/.local/share/mise/installs/node/lts).",
    )
    p_host.add_argument("--operator-url", default="http://127.0.0.1:18080", help="Operator URL for live drain check.")
    p_host.set_defaults(func=cmd_host_upgrade)

    p_verify = sub.add_parser("verify-local", help="Run clean-env local lint, deny, hygiene, and test gates.")
    p_verify.add_argument("--fast", action="store_true", help="Run only container pin contract tests instead of full workspace suite.")
    p_verify.set_defaults(func=cmd_verify_local)

    args = parser.parse_args()
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
