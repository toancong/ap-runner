#!/usr/bin/env python3
"""Offline tests: dispatch and isolation checks; no install, device login or vendor calls."""
from pathlib import Path
from types import SimpleNamespace
from unittest import TestCase, main
from unittest.mock import patch

import managed_cli as cli


class ManagedCliTests(TestCase):
    home = Path("/var/lib/ap-runner-cli/codex")

    def assert_manual_only(self, driver, action):
        with patch.object(cli.subprocess, "run") as run, self.assertRaisesRegex(ValueError, "official vendor"):
            cli.command(driver, action, self.home)
        run.assert_not_called()

    def test_codex_install_is_never_dispatched(self):
        self.assert_manual_only("codex", "install")

    def test_codex_update_does_not_implicitly_unpin(self):
        self.assert_manual_only("codex", "update")

    def test_claude_update_is_vendor_managed(self):
        self.assert_manual_only("claude", "update")

    def test_vendor_auth_uses_interactive_supported_argv(self):
        for provider, login, logout in [
            ("codex", ["login", "--device-auth"], ["logout"]),
            ("agy", ["login", "--no-browser"], ["logout"]),
            ("claude", ["auth", "login"], ["auth", "logout"]),
        ]:
            with self.subTest(provider=provider):
                binary = str(self.home / ".local/bin" / provider)
                self.assertEqual(cli.command(provider, "login", self.home), [binary, *login])
                self.assertEqual(cli.command(provider, "logout", self.home), [binary, *logout])

    def test_auth_status_uses_native_provider_commands(self):
        for provider, status in [
            ("codex", ["login", "status"]),
            ("agy", ["login", "--status"]),
            ("claude", ["auth", "status"]),
        ]:
            with self.subTest(provider=provider):
                self.assertEqual(cli.command(provider, "status", self.home)[1:], status)

    def test_agy_install_and_update_are_manual(self):
        for action in ("install", "update"):
            self.assert_manual_only("agy", action)

    def test_no_version_or_registry_override_is_dispatched(self):
        for action in ("--registry", "file:/tmp/example", "latest", "2.1.0/bin"):
            self.assert_manual_only("codex", action)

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

    def test_vendor_installation_guidance_uses_official_https_origins(self):
        from urllib.parse import urlsplit
        for driver, host in [("codex", "developers.openai.com"), ("agy", "antigravity.google"),
                             ("claude", "code.claude.com")]:
            url = urlsplit(cli.VENDOR_DOCS[driver])
            self.assertEqual((url.scheme, url.netloc), ("https", host))

    def test_installer_urls_are_never_opened_or_followed(self):
        with patch("urllib.request.urlopen") as fetch:
            for url in ("http://antigravity.google/cli/install.sh", "https://not-vendor.invalid/install.sh"):
                self.assert_manual_only("agy", url)
        fetch.assert_not_called()

    def test_agy_auth_does_not_accept_personal_bus(self):
        with patch("pathlib.Path.lstat", side_effect=FileNotFoundError), \
                self.assertRaisesRegex(ValueError, "dedicated.*keyring"):
            cli.agy_bus(1234)


if __name__ == "__main__":
    main()
