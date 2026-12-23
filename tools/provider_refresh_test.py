#!/usr/bin/env python3
"""Unit tests for tools/provider_refresh.py (offline, zero host/Docker/network effects)."""

from __future__ import annotations

import argparse
import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import provider_refresh as pr


class ProviderRefreshTests(unittest.TestCase):
    def test_image_build_rejects_latest_and_mutable_tags(self) -> None:
        for bad in ("latest", "LATEST", "stable", "current", "", "bad tag"):
            with self.assertRaises(RuntimeError):
                pr.validate_candidate_tag_suffix(bad)
        self.assertEqual(pr.validate_candidate_tag_suffix("refresh-20261222-120000Z"), "refresh-20261222-120000Z")

    def test_image_build_refuses_existing_candidate_tag(self) -> None:
        args = argparse.Namespace(tag_suffix="refresh-20261222-010203Z", apply=True)
        existing_ok = mock.Mock(returncode=0)
        with mock.patch.object(pr.subprocess, "run", return_value=existing_ok):
            with self.assertRaisesRegex(RuntimeError, "refusing to overwrite existing candidate tag"):
                pr.cmd_image_build(args)

    def test_openrouter_toml_parser_handles_comments_single_quotes_and_custom_id(self) -> None:
        toml_text = """
[[agents]] # trailing comment
id = 'custom-or-route'
kind = 'api'
base_url = "https://openrouter.ai/api/v1" # inline comment
model = 'openrouter/free' # primary
fallback_models = [
  # 'commented/model:free',
  'nvidia/nemotron-3-ultra-550b-a55b:free', # comment
  "z-ai/glm-5.3:free",
]
"""
        models = pr.parse_openrouter_models_from_text(toml_text)
        self.assertEqual(
            models,
            [
                "openrouter/free",
                "nvidia/nemotron-3-ultra-550b-a55b:free",
                "z-ai/glm-5.3:free",
            ],
        )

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
            bridge_bin="a2a-bridge",
            skip_drain_check=False,
        )
        with mock.patch.object(
            pr,
            "fetch_kiro_manifest",
            return_value=(pins["kiro_version"], {"darwin_zip": "0" * 64}),
        ):
            with self.assertRaisesRegex(RuntimeError, "--confirm-paused is required"):
                pr.cmd_host_upgrade(args)

    def test_host_upgrade_refuses_to_overwrite_existing_rollback_archive(self) -> None:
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
                bridge_bin="a2a-bridge",
                skip_drain_check=True,
            )
            with mock.patch.object(
                pr,
                "fetch_kiro_manifest",
                return_value=(pins["kiro_version"], {"darwin_zip": "0" * 64}),
            ):
                with self.assertRaisesRegex(RuntimeError, "refusing to overwrite existing rollback archive"):
                    pr.cmd_host_upgrade(args)
            self.assertEqual((rb / "prev-node-modules.tgz").read_bytes(), b"original backup")

    def test_check_operator_drained_refuses_active_tasks_even_with_zero_gauges(self) -> None:
        fake_resp = mock.MagicMock()
        fake_resp.__enter__.return_value.read.return_value = (
            b"bridge_queue_depth 0\nbridge_turns_in_flight 0\n"
        )
        fake_tasks = mock.Mock(stdout="t-123 working codex\n")
        with mock.patch.object(pr.urllib.request, "urlopen", return_value=fake_resp), mock.patch.object(
            pr.subprocess, "run", return_value=fake_tasks
        ):
            with self.assertRaisesRegex(RuntimeError, "active/pending tasks"):
                pr.check_operator_drained("http://127.0.0.1:18080", "a2a-bridge")

    def test_host_upgrade_passes_explicit_prefix_and_scrubs_npm_config_prefix(self) -> None:
        pins = pr.read_current_pins()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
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
            fake_zip = b"fake-kiro-zip"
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
                bridge_bin="a2a-bridge",
                skip_drain_check=True,
            )
            with mock.patch.dict(os.environ, {"npm_config_prefix": "/evil/other/prefix"}), mock.patch.object(
                pr, "fetch_kiro_manifest", return_value=(pins["kiro_version"], {"darwin_zip": fake_sha})
            ), mock.patch.object(pr, "fetch_bytes", return_value=fake_zip), mock.patch.object(
                pr.subprocess, "run", side_effect=fake_run
            ), mock.patch.object(
                pr.subprocess, "check_output", side_effect=fake_check_output
            ):
                rc = pr.cmd_host_upgrade(args)
            self.assertEqual(rc, 0)
            npm_global = [c for c in captured_calls if c[0][:3] == ["npm", "install", "-g"]]
            self.assertEqual(len(npm_global), 1)
            cmd, env = npm_global[0]
            self.assertIn("--prefix", cmd)
            self.assertIn(str(node_prefix.resolve()), cmd)
            assert env is not None
            self.assertNotIn("npm_config_prefix", env)


if __name__ == "__main__":
    unittest.main()
