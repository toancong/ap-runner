#!/usr/bin/env python3
"""Offline tests: dispatch and isolation checks; no install, device login or vendor calls."""
from pathlib import Path
from types import SimpleNamespace
from unittest import TestCase, main
from unittest.mock import patch

import hashlib
import io
import managed_cli as cli


class ManagedCliTests(TestCase):
    home = Path("/var/lib/ap-runner-cli/codex")

    def test_codex_install_defaults_to_managed_version(self):
        self.assertEqual(
            cli.command("codex", "install", self.home, None, None),
            ["/usr/bin/npm", "install", "--global", "--prefix", str(self.home / ".local"),
             "--registry", "https://registry.npmjs.org/", "@openai/codex@0.179.0"],
        )

    def test_codex_update_does_not_implicitly_unpin(self):
        with self.assertRaisesRegex(ValueError, "explicit --version"):
            cli.command("codex", "update", self.home, None, None)

    def test_claude_update_uses_vendor_npm_package(self):
        self.assertEqual(cli.command("claude", "update", self.home, None, None)[-1],
                         "@anthropic-ai/claude-code@latest")

    def test_vendor_auth_uses_interactive_supported_argv(self):
        for provider, login, logout in [
            ("codex", ["login", "--device-auth"], ["logout"]),
            ("agy", ["login", "--no-browser"], ["logout"]),
            ("claude", ["auth", "login"], ["auth", "logout"]),
        ]:
            with self.subTest(provider=provider):
                binary = str(self.home / ".local/bin" / provider)
                self.assertEqual(cli.command(provider, "login", self.home, None, None), [binary, *login])
                self.assertEqual(cli.command(provider, "logout", self.home, None, None), [binary, *logout])

    def test_auth_status_uses_native_provider_commands(self):
        for provider, status in [
            ("codex", ["login", "status"]),
            ("agy", ["login", "--status"]),
            ("claude", ["auth", "status"]),
        ]:
            with self.subTest(provider=provider):
                self.assertEqual(cli.command(provider, "status", self.home, None, None)[1:], status)

    def test_agy_install_explicitly_targets_dedicated_bin_directory(self):
        path = self.home / "installer"
        self.assertEqual(cli.command("agy", "install", self.home, None, path),
                         ["/bin/bash", str(path), "--dir", str(self.home / ".local/bin")])
        self.assertEqual(cli.command("agy", "update", self.home, None, None),
                         [str(self.home / ".local/bin/agy"), "update"])

    def test_only_version_tokens_can_be_passed_to_npm(self):
        for version in ("--registry", "file:/tmp/example", "latest", "2.1.0/bin"):
            with self.subTest(version=version), self.assertRaisesRegex(ValueError, "numeric version"):
                cli.command("codex", "update", self.home, version, None)

    def test_ambient_credentials_and_session_are_not_inherited(self):
        with patch.dict("os.environ", {"PATH": "/tmp/evil", "OPENAI_API_KEY": "dummy",
                        "ANTHROPIC_API_KEY": "dummy", "GEMINI_API_KEY": "dummy",
                        "DBUS_SESSION_BUS_ADDRESS": "unix:path=/home/personal/bus",
                        "CODEX_HOME": "/home/personal/.codex", "HTTP_PROXY": "http://proxy.invalid",
                        "NPM_CONFIG_REGISTRY": "https://untrusted.invalid"}):
            env = cli.clean_env(self.home)
        self.assertEqual(env["HOME"], str(self.home))
        self.assertEqual(env["PATH"], "/usr/bin:/bin")
        self.assertTrue({"OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY",
                         "DBUS_SESSION_BUS_ADDRESS", "CODEX_HOME", "HTTP_PROXY",
                         "NPM_CONFIG_REGISTRY"}.isdisjoint(env))

    def test_account_check_refuses_wrong_uid_and_supplementary_access(self):
        cli_account = SimpleNamespace(pw_uid=40, pw_gid=41, pw_dir="/var/lib/ap-runner-cli")
        runner_account = SimpleNamespace(pw_uid=50, pw_gid=51, pw_dir="/var/lib/ap-runner")
        for identity in [(0, 0, []), (50, 51, [51]), (40, 41, [41, 51])]:
            with self.subTest(identity=identity), self.assertRaisesRegex(ValueError, "ap-runner-cli"):
                cli.validate_account(cli_account, runner_account, *identity)
        self.assertEqual(cli.validate_account(cli_account, runner_account, 40, 41, [41]),
                         Path("/var/lib/ap-runner-cli"))

    def test_account_check_refuses_shared_runner_uid_or_gid(self):
        cli_account = SimpleNamespace(pw_uid=40, pw_gid=41, pw_dir="/var/lib/ap-runner-cli")
        for uid, gid in [(40, 51), (50, 41)]:
            runner_account = SimpleNamespace(pw_uid=uid, pw_gid=gid)
            with self.subTest(uid=uid, gid=gid), self.assertRaisesRegex(ValueError, "ap-runner-cli"):
                cli.validate_account(cli_account, runner_account, 40, 41, [41])

    def test_installer_is_fetched_from_fixed_vendor_origin_and_verifies_pin(self):
        data = b"#!/bin/bash\n"
        with patch.object(cli, "build_opener") as opener:
            opener.return_value.open.side_effect = lambda *a, **k: io.BytesIO(data)
            self.assertEqual(cli.official_installer(hashlib.sha256(data).hexdigest()), data)
            opener.return_value.open.assert_called_once_with(cli.AGY_INSTALL_URL, timeout=30)
            with self.assertRaisesRegex(ValueError, "SHA-256"):
                cli.official_installer("0" * 64)

    def test_installer_rejects_cross_origin_redirect(self):
        for url in ("http://antigravity.google/cli/install.sh", "https://not-vendor.invalid/install.sh"):
            with self.subTest(url=url), self.assertRaisesRegex(ValueError, "official HTTPS origin"):
                cli.OfficialInstallerRedirects().redirect_request(None, None, 302, "", {}, url)

    def test_agy_auth_does_not_accept_personal_bus(self):
        with patch("pathlib.Path.lstat", side_effect=FileNotFoundError), \
                self.assertRaisesRegex(ValueError, "dedicated.*keyring"):
            cli.agy_bus(1234)


if __name__ == "__main__":
    main()
