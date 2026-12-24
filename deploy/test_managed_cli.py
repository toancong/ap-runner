#!/usr/bin/env python3
"""Offline command and trust-boundary tests; no vendor calls."""
from pathlib import Path
from types import SimpleNamespace
from unittest import TestCase, main
from unittest.mock import patch
import managed_cli as cli


class ManagedCliTests(TestCase):
    def test_all_provider_lifecycle_actions_use_same_managed_entry_point(self):
        for driver in cli.VENDOR_DOCS:
            for action in ("login", "logout", "status"):
                self.assertEqual(cli.command(driver, action, "reviewed", "/private/state", Path("/usr/bin/ap-runner")),
                                 ["/usr/bin/ap-runner", "cli-auth", "--state", "/private/state",
                                  "--profile", "reviewed", "--driver", driver, "--action", action])

    def test_install_update_are_always_manual(self):
        for driver in cli.VENDOR_DOCS:
            for action in ("install", "update", "--registry"):
                with self.subTest(driver=driver, action=action), patch.object(cli.subprocess, "run") as run, self.assertRaisesRegex(ValueError, "official vendor"):
                    cli.command(driver, action, driver, "/private/state", Path("/usr/bin/ap-runner"))
                run.assert_not_called()

    def test_ambient_provider_credentials_and_host_sessions_never_forwarded(self):
        with patch.dict("os.environ", {"PATH": "/tmp/evil", "OPENAI_API_KEY": "dummy",
                        "ANTHROPIC_API_KEY": "dummy", "GEMINI_API_KEY": "dummy",
                        "DBUS_SESSION_BUS_ADDRESS": "unix:path=/home/personal/bus",
                        "CODEX_HOME": "/home/personal/.codex", "HTTP_PROXY": "http://proxy.invalid"}):
            env = cli.clean_env()
        self.assertEqual(env["PATH"], "/usr/bin:/bin")
        self.assertTrue({"OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY",
                         "DBUS_SESSION_BUS_ADDRESS", "CODEX_HOME", "HTTP_PROXY"}.isdisjoint(env))

    def test_service_identity_and_groups(self):
        runner = SimpleNamespace(pw_uid=50, pw_gid=51, pw_dir="/var/lib/ap-runner")
        for identity in [(0, 0, []), (40, 41, [41]), (50, 51, [41, 51])]:
            with self.subTest(identity=identity), self.assertRaisesRegex(ValueError, "ap-runner"):
                cli.validate_account(runner, *identity)
        cli.validate_account(runner, 50, 51, [51])

    def test_refuse_unsafe_profile(self):
        for name in ("../other", "/tmp/man", "contains space", "a\n"):
            with self.assertRaises(ValueError):
                cli.validate_profile(name)

    def test_login_requires_interactive_private_terminal(self):
        args = SimpleNamespace(provider="codex", action="login", profile=None, state="/private/state", runner=None)
        with patch.object(cli, "validate_account"), patch.object(cli.pwd, "getpwnam"), \
             patch.object(cli.sys.stdin, "isatty", return_value=False), patch.object(cli.subprocess, "run") as run:
            with self.assertRaisesRegex(ValueError, "private interactive"):
                cli.manage(args)
        run.assert_not_called()

    def test_status_dispatches_inside_managed_runtime_without_host_cli(self):
        args = SimpleNamespace(provider="claude", action="status", profile=None, state="/private/state", runner=None)
        with patch.object(cli, "validate_account"), patch.object(cli.pwd, "getpwnam"), \
             patch.object(cli, "runner_executable", return_value=Path("/opt/ap-runner/current/ap-runner")), \
             patch.object(cli.subprocess, "run") as run:
            cli.manage(args)
        run.assert_called_once_with(["/opt/ap-runner/current/ap-runner", "cli-auth", "--state", "/private/state",
                                    "--profile", "claude", "--driver", "claude", "--action", "status"],
                                    cwd="/var/lib/ap-runner", env=cli.clean_env(), check=True)

    def test_version_reports_manifest_not_vendor_process(self):
        args = SimpleNamespace(provider="agy", action="version", profile="reviewed", state="/private/state", runner=None)
        with patch.object(cli, "validate_account"), patch.object(cli.pwd, "getpwnam"), \
             patch.object(cli, "staged_version", return_value="1.6.0"), patch.object(cli.subprocess, "run") as run, \
             patch("builtins.print") as output:
            cli.manage(args)
        output.assert_called_once_with("Staged version: 1.6.0; run Doctor to verify executable compatibility.")
        run.assert_not_called()

    def test_vendor_installation_guidance_uses_official_https_origins(self):
        from urllib.parse import urlsplit
        for driver, host in [("codex", "developers.openai.com"), ("agy", "antigravity.google"),
                             ("claude", "code.claude.com")]:
            url = urlsplit(cli.VENDOR_DOCS[driver])
            self.assertEqual((url.scheme, url.netloc), ("https", host))


if __name__ == "__main__":
    main()
