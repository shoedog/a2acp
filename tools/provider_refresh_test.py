#!/usr/bin/env python3
"""Unit tests for tools/provider_refresh.py (offline, zero host/Docker/network effects)."""

from __future__ import annotations

import argparse
import io
import json
import os
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest import mock

import provider_refresh as pr


def _make_fake_kiro_zip() -> bytes:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as zf:
        zf.writestr("kirocli/install.sh", "#!/bin/sh\nexit 0\n")
    return buf.getvalue()


def _mock_urlopen_responses(payloads: list[bytes]) -> list[mock.MagicMock]:
    responses: list[mock.MagicMock] = []
    for body in payloads:
        resp = mock.MagicMock()
        resp.__enter__.return_value.read.return_value = body
        responses.append(resp)
    return responses


class ProviderRefreshTests(unittest.TestCase):
    def test_image_build_rejects_latest_and_mutable_tags(self) -> None:
        for bad in ("latest", "LATEST", "stable", "current", "", "bad tag"):
            with self.assertRaises(RuntimeError):
                pr.validate_candidate_tag_suffix(bad)
        self.assertEqual(
            pr.validate_candidate_tag_suffix("refresh-20261222-120000Z-abc123"),
            "refresh-20261222-120000Z-abc123",
        )

    def test_image_build_refuses_existing_candidate_tag_and_inspect_errors(self) -> None:
        args = argparse.Namespace(tag_suffix="refresh-20261222-010203Z-111111", apply=True)
        existing_ok = mock.Mock(returncode=0, stderr="")
        with mock.patch.object(pr.subprocess, "run", return_value=existing_ok):
            with self.assertRaisesRegex(RuntimeError, "refusing to overwrite existing candidate tag"):
                pr.cmd_image_build(args)

        daemon_down = mock.Mock(returncode=1, stderr="Cannot connect to the Docker daemon")
        with mock.patch.object(pr.subprocess, "run", return_value=daemon_down):
            with self.assertRaisesRegex(RuntimeError, "docker image inspect failed"):
                pr.cmd_image_build(args)

    def test_openrouter_toml_parser_handles_fallback_quoted_keys_brackets_and_host_check(self) -> None:
        toml_text = """
[[agents]] # ACP agent named openrouter must NOT be treated as OpenRouter API
id = "openrouter"
kind = "acp"
model = "not-openrouter/model"

[[agents]] # Unrelated API host with openrouter.ai only in path must NOT match
id = "evil-proxy"
kind = "api"
base_url = "https://example.com/openrouter.ai/api/v1"
model = "evil/model"

[[agents]] # trailing comment
id = 'custom-or-route'
kind = 'api'
"base_url" = "https://openrouter.ai/api/v1" # quoted key + inline comment
model = 'openrouter/free' # primary
fallback_models = [
  # 'commented/model:free',
  'nvidia/nemotron-3-ultra-550b-a55b:free', # comment
  "z-ai/glm-5.3[preview]:free",
]
"""
        expected = [
            "openrouter/free",
            "nvidia/nemotron-3-ultra-550b-a55b:free",
            "z-ai/glm-5.3[preview]:free",
        ]
        # Verify active parser (tomllib on 3.11+, fallback on 3.9/3.10) AND explicitly test fallback.
        self.assertEqual(pr.parse_openrouter_models_from_text(toml_text), expected)
        with mock.patch.object(pr, "tomllib", None):
            self.assertEqual(pr.parse_openrouter_models_from_text(toml_text), expected)

    def test_check_errors_on_missing_explicit_operator_config(self) -> None:
        args = argparse.Namespace(
            json=True,
            operator_config="/nonexistent/path/to/a2a-bridge.toml",
            skip_openrouter=False,
        )
        fake_upstream = {
            "claude_acp": "0.119.2",
            "claude_sdk": "0.3.355",
            "claude_code": "2.1.355",
            "codex_acp": "2.17.0",
            "codex_declared_range": "^0.179.0",
            "codex_cli": "0.179.0",
            "opencode": "1.19.6",
            "kiro_version": "3.14.0",
            "kiro_amd64_sha256": "a" * 64,
            "kiro_arm64_sha256": "b" * 64,
            "kiro_darwin_sha256": "c" * 64,
            "local_clis": {},
        }
        with mock.patch.object(pr, "discover_upstream", return_value=fake_upstream):
            with self.assertRaisesRegex(RuntimeError, "explicit --operator-config path not found"):
                pr.cmd_check(args)

    def test_host_upgrade_refuses_without_confirm_paused(self) -> None:
        pins = pr.read_current_pins()
        args = argparse.Namespace(
            apply=True,
            confirm_paused=False,
            rollback_dir="/tmp/should-not-be-created",
            node_prefix="/tmp/node",
            operator_url="http://127.0.0.1:18080",
        )
        with mock.patch.object(
            pr,
            "fetch_kiro_manifest",
            return_value=(pins["kiro_version"], {"darwin_zip": "0" * 64}),
        ):
            with self.assertRaisesRegex(RuntimeError, "--confirm-paused is required"):
                pr.cmd_host_upgrade(args)

    def test_host_upgrade_atomically_refuses_reused_or_existing_rollback_dir(self) -> None:
        pins = pr.read_current_pins()
        with tempfile.TemporaryDirectory() as tmp:
            rb = Path(tmp) / "rollback"
            rb.mkdir()
            (rb / "prev-node-modules.tgz").write_bytes(b"original backup")
            args = argparse.Namespace(
                apply=True,
                confirm_paused=True,
                rollback_dir=str(rb),
                node_prefix=tmp,
                operator_url="http://127.0.0.1:18080",
            )
            with mock.patch.object(
                pr,
                "fetch_kiro_manifest",
                return_value=(pins["kiro_version"], {"darwin_zip": "0" * 64}),
            ):
                with self.assertRaisesRegex(RuntimeError, "existing rollback path"):
                    pr.cmd_host_upgrade(args)
            self.assertEqual((rb / "prev-node-modules.tgz").read_bytes(), b"original backup")

            # Simulate a concurrent race where rollback_dir appears between lexists() and os.mkdir().
            rb_race = Path(tmp) / "rollback-race"
            fake_zip = _make_fake_kiro_zip()
            fake_sha = pr.hashlib.sha256(fake_zip).hexdigest()
            args_race = argparse.Namespace(
                apply=True,
                confirm_paused=True,
                rollback_dir=str(rb_race),
                node_prefix=tmp,
                operator_url="http://127.0.0.1:18080",
            )
            with mock.patch.object(
                pr,
                "fetch_kiro_manifest",
                return_value=(pins["kiro_version"], {"darwin_zip": fake_sha}),
            ), mock.patch.object(pr, "fetch_bytes", return_value=fake_zip), mock.patch.object(
                pr, "check_operator_drained", side_effect=lambda _u: rb_race.mkdir()
            ):
                with self.assertRaisesRegex(RuntimeError, "existing rollback directory"):
                    pr.cmd_host_upgrade(args_race)

    def test_check_operator_drained_distinguishes_active_tasks_rpc_errors_and_terminal_history(self) -> None:
        zero_metrics = b"bridge_queue_depth 0\nbridge_turns_in_flight 0\n"

        # 1. Working task must block even when gauges are zero.
        working_rpc = json.dumps(
            {"jsonrpc": "2.0", "id": 1, "result": {"tasks": [{"id": "t-1", "state": "working", "workflow": "x"}]}}
        ).encode("utf-8")
        with mock.patch.object(
            pr.urllib.request, "urlopen", side_effect=_mock_urlopen_responses([zero_metrics, working_rpc])
        ):
            with self.assertRaisesRegex(RuntimeError, "active/pending tasks"):
                pr.check_operator_drained("http://127.0.0.1:18080")

        # 2. JSON-RPC error must fail closed (never treated as empty list).
        error_rpc = json.dumps(
            {"jsonrpc": "2.0", "id": 1, "error": {"code": -32000, "message": "store unavailable"}}
        ).encode("utf-8")
        with mock.patch.object(
            pr.urllib.request, "urlopen", side_effect=_mock_urlopen_responses([zero_metrics, error_rpc])
        ):
            with self.assertRaisesRegex(RuntimeError, "ListTasks RPC returned error"):
                pr.check_operator_drained("http://127.0.0.1:18080")

        # 3. Missing result.tasks array must fail closed.
        missing_tasks_rpc = json.dumps({"jsonrpc": "2.0", "id": 1, "result": {}}).encode("utf-8")
        with mock.patch.object(
            pr.urllib.request, "urlopen", side_effect=_mock_urlopen_responses([zero_metrics, missing_tasks_rpc])
        ):
            with self.assertRaisesRegex(RuntimeError, "missing result.tasks array"):
                pr.check_operator_drained("http://127.0.0.1:18080")

        # 4. Terminal historical tasks (completed/failed/canceled/interrupted) pass cleanly when
        # /admin/sessions reports zero in-flight sessions.
        terminal_rpc = json.dumps(
            {
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "tasks": [
                        {"id": "t-done", "state": "completed", "workflow": "design"},
                        {"id": "t-fail", "state": "failed", "workflow": "design"},
                        {"id": "t-cancel", "state": "canceled", "workflow": "design"},
                    ]
                },
            }
        ).encode("utf-8")
        empty_sessions = json.dumps(
            {"draining": False, "count": 0, "inFlightCount": 0, "sessions": []}
        ).encode("utf-8")
        with mock.patch.object(
            pr.urllib.request,
            "urlopen",
            side_effect=_mock_urlopen_responses([zero_metrics, terminal_rpc, empty_sessions]),
        ):
            pr.check_operator_drained("http://127.0.0.1:18080")

        # 5. In-flight warm session reported by /admin/sessions must block even with zero gauges.
        busy_sessions = json.dumps(
            {"draining": False, "count": 1, "inFlightCount": 1, "sessions": [{"contextId": "c1", "inFlight": True}]}
        ).encode("utf-8")
        with mock.patch.object(
            pr.urllib.request,
            "urlopen",
            side_effect=_mock_urlopen_responses([zero_metrics, terminal_rpc, busy_sessions]),
        ):
            with self.assertRaisesRegex(RuntimeError, "in-flight warm session"):
                pr.check_operator_drained("http://127.0.0.1:18080")

        # 6. Malformed boolean inFlightCount must fail closed (bool is a subclass of int in Python).
        bool_sessions = json.dumps(
            {"draining": False, "count": 0, "inFlightCount": False, "sessions": []}
        ).encode("utf-8")
        with mock.patch.object(
            pr.urllib.request,
            "urlopen",
            side_effect=_mock_urlopen_responses([zero_metrics, terminal_rpc, bool_sessions]),
        ):
            with self.assertRaisesRegex(RuntimeError, "malformed payload"):
                pr.check_operator_drained("http://127.0.0.1:18080")

        # 7. 404 on /admin/sessions (older pre-drain server) degrades cleanly.
        not_found = pr.urllib.error.HTTPError(
            "http://127.0.0.1:18080/admin/sessions", 404, "Not Found", hdrs=None, fp=None  # type: ignore[arg-type]
        )
        responses = _mock_urlopen_responses([zero_metrics, terminal_rpc]) + [not_found]
        with mock.patch.object(pr.urllib.request, "urlopen", side_effect=responses):
            pr.check_operator_drained("http://127.0.0.1:18080")

    def test_host_upgrade_passes_explicit_prefix_scrubs_env_and_isolates_home(self) -> None:
        pins = pr.read_current_pins()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_home = root / "home"
            (fake_home / ".local/bin").mkdir(parents=True)
            (fake_home / ".local/bin/kiro-cli").write_bytes(b"tiny-fake-kiro")

            node_prefix = root / "node"
            nm = node_prefix / "lib/node_modules"
            (nm / "@agentclientprotocol/claude-agent-acp/node_modules/@anthropic-ai/claude-agent-sdk").mkdir(parents=True)
            (nm / "@agentclientprotocol/codex-acp/node_modules/@openai/codex").mkdir(parents=True)
            (nm / "@openai/codex").mkdir(parents=True)
            (nm / "opencode-ai").mkdir(parents=True)
            (node_prefix / "bin").mkdir(parents=True)
            (nm / "@agentclientprotocol/claude-agent-acp/package.json").write_text(
                f'{{"version":"{pins["claude_acp"]}"}}'
            )
            (nm / "@agentclientprotocol/claude-agent-acp/node_modules/@anthropic-ai/claude-agent-sdk/package.json").write_text(
                f'{{"version":"{pins["claude_sdk"]}","claudeCodeVersion":"{pins["claude_code"]}"}}'
            )
            (nm / "@agentclientprotocol/codex-acp/package.json").write_text(
                f'{{"version":"{pins["codex_acp"]}"}}'
            )
            (nm / "@agentclientprotocol/codex-acp/node_modules/@openai/codex/package.json").write_text(
                f'{{"version":"{pins["codex_cli"]}"}}'
            )
            (nm / "@openai/codex/package.json").write_text(f'{{"version":"{pins["codex_cli"]}"}}')

            rb = root / "rollback"
            fake_zip = _make_fake_kiro_zip()
            fake_sha = pr.hashlib.sha256(fake_zip).hexdigest()
            captured_calls: list[tuple[list[str], dict[str, str] | None]] = []

            def fake_run(cmd: list[str], **kwargs: object) -> mock.Mock:
                captured_calls.append((list(cmd), kwargs.get("env")))  # type: ignore[arg-type]
                return mock.Mock(returncode=0, stdout="")

            def fake_check_output(cmd: list[str], **kwargs: object) -> str:
                if "opencode" in cmd[0]:
                    return pins["opencode"] + "\n"
                return f"kiro-cli {pins['kiro_version']}\n"

            args = argparse.Namespace(
                apply=True,
                confirm_paused=True,
                rollback_dir=str(rb),
                node_prefix=str(node_prefix),
                operator_url="http://127.0.0.1:18080",
            )
            with mock.patch.dict(
                os.environ, {"HOME": str(fake_home), "npm_config_prefix": "/evil/other/prefix"}
            ), mock.patch.object(Path, "home", return_value=fake_home), mock.patch.object(
                pr, "fetch_kiro_manifest", return_value=(pins["kiro_version"], {"darwin_zip": fake_sha})
            ), mock.patch.object(pr, "fetch_bytes", return_value=fake_zip), mock.patch.object(
                pr, "check_operator_drained", return_value=None
            ), mock.patch.object(
                pr.subprocess, "run", side_effect=fake_run
            ), mock.patch.object(
                pr.subprocess, "check_output", side_effect=fake_check_output
            ):
                rc = pr.cmd_host_upgrade(args)
            self.assertEqual(rc, 0)
            self.assertEqual((rb / "kiro-cli.prev").read_bytes(), b"tiny-fake-kiro")
            npm_global = [c for c in captured_calls if c[0][:3] == ["npm", "install", "-g"]]
            self.assertEqual(len(npm_global), 1)
            cmd, env = npm_global[0]
            self.assertIn("--prefix", cmd)
            self.assertIn(str(node_prefix.resolve()), cmd)
            assert env is not None
            self.assertNotIn("npm_config_prefix", env)


if __name__ == "__main__":
    unittest.main()
