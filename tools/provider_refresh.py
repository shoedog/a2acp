#!/usr/bin/env python3
"""Routine provider/ACP pin discovery, repo pin updates, and clean-env local gates.

Authority boundary:
- `check` performs read-only registry/manifest queries and local CLI version inspection.
  It never installs packages, starts provider sessions, sends prompts, or mutates files.
- `apply` updates pinned versions in repository files only. It never commits, tags,
  builds images, mutates host packages, or touches the running operator.
- `verify-local` runs deterministic local Rust/hygiene/compatibility checks with host
  Claude auth overrides scrubbed so OAuth refusal tests do not inherit shell credentials.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import urllib.request
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
READER_FILE = REPO_ROOT / "deploy/containers/reader.Containerfile"
READER_PINS_TEST = REPO_ROOT / "bin/a2a-bridge/tests/reader_dependency_pins.rs"
OPENCODE_CONTRACT_TEST = REPO_ROOT / "bin/a2a-bridge/tests/opencode_container_contract.rs"
SONNET_SETTINGS = REPO_ROOT / "deploy/containers/claude-sonnet-impl-settings.json"
OPUS_SETTINGS = REPO_ROOT / "deploy/containers/claude-opus-impl-settings.json"
CARGO_TOML = REPO_ROOT / "Cargo.toml"

KIRO_MANIFEST_URL = "https://prod.download.cli.kiro.dev/stable/latest/manifest.json"
NPM_REGISTRY = "https://registry.npmjs.org"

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


def fetch_json(url: str) -> Any:
    req = urllib.request.Request(url, headers={"User-Agent": "a2a-bridge-provider-refresh/1.0"})
    with urllib.request.urlopen(req, timeout=30) as resp:
        return json.loads(resp.read().decode("utf-8"))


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
            local_clis[name] = (res.stdout.strip() or res.stderr.strip()).splitlines()[0] if (res.stdout or res.stderr) else ""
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
        print(json.dumps({"current": current, "upstream": upstream}, indent=2))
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
    print("  3. Build candidate reader + toolchain images under refresh-YYYYMMDD tags.")
    print("  4. Run tools/provider_refresh.py verify-local.")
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
    p_check.set_defaults(func=cmd_check)

    p_apply = sub.add_parser("apply", help="Apply discovered provider/ACP pins to repo files.")
    p_apply.add_argument("--opus-model", help="Set ANTHROPIC_DEFAULT_OPUS_MODEL pin (e.g. claude-opus-5-6).")
    p_apply.add_argument("--sonnet-model", help="Set ANTHROPIC_DEFAULT_SONNET_MODEL pin (e.g. claude-sonnet-5-6).")
    p_apply.add_argument("--bridge-version", help="Bump [workspace.package].version and Cargo.lock workspace entries.")
    p_apply.add_argument("--dry-run", action="store_true", help="Preview files that would change.")
    p_apply.set_defaults(func=cmd_apply)

    p_verify = sub.add_parser("verify-local", help="Run clean-env local lint, deny, hygiene, and test gates.")
    p_verify.add_argument("--fast", action="store_true", help="Run only container pin contract tests instead of full workspace suite.")
    p_verify.set_defaults(func=cmd_verify_local)

    args = parser.parse_args()
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
