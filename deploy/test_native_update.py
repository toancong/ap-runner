import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

from native_update import NativeUnit, UpdateError, activate, fetch_release, parse_release


class NativeUpdateTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.old = self.root / "releases" / "old"
        self.new = self.root / "releases" / "new"
        for path in self.old, self.new:
            path.mkdir(parents=True)
            (path / "ap-runner").touch()
        self.current = self.root / "current"
        self.current.symlink_to(self.old)
        self.unit = Mock()

    def run_update(self, rollback=True):
        activate(self.current, self.new, self.unit, self.old.name if rollback else None)

    def test_drain_failure_keeps_original_binary_and_does_not_start(self):
        self.unit.drain.side_effect = UpdateError("drain timeout")
        with self.assertRaisesRegex(UpdateError, "drain timeout"):
            self.run_update()
        self.assertEqual(self.current.resolve(), self.old)
        self.unit.start.assert_not_called()

    def test_swap_only_after_drain_and_health_checks_new_binary(self):
        self.unit.drain.side_effect = lambda: self.assertEqual(self.current.resolve(), self.old)
        self.unit.start.side_effect = lambda path: self.assertEqual(self.current.resolve() / "ap-runner", path)
        self.run_update()
        self.assertEqual(self.current.resolve(), self.new)
        self.unit.start.assert_called_once_with(self.new / "ap-runner")

    def test_failed_health_rolls_back_only_after_new_unit_is_safe_to_replace(self):
        self.unit.start.side_effect = [UpdateError("health failed"), None]
        with self.assertRaisesRegex(UpdateError, "Rolled back"):
            self.run_update()
        self.assertEqual(self.current.resolve(), self.old)
        self.unit.settle_failed_start.assert_called_once()
        self.assertEqual(self.unit.start.call_count, 2)

    def test_failed_health_with_unsettled_jobs_does_not_switch_back(self):
        self.unit.start.side_effect = UpdateError("health failed")
        self.unit.settle_failed_start.side_effect = UpdateError("not settled")
        with self.assertRaisesRegex(UpdateError, "not settled"):
            self.run_update()
        self.assertEqual(self.current.resolve(), self.new)

    def test_automatic_rollback_requires_explicit_compatible_prior_version(self):
        self.unit.start.side_effect = UpdateError("health failed")
        with self.assertRaisesRegex(UpdateError, "compatibility"):
            self.run_update(rollback=False)
        self.assertEqual(self.current.resolve(), self.new)
        self.unit.settle_failed_start.assert_not_called()

    def test_version_and_source_commit_are_exact(self):
        self.assertEqual(parse_release("v1.2.3", "a" * 40, "b" * 64),
                         ("v1.2.3", "a" * 40, "b" * 64))
        for version, source, digest in [
            ("latest", "a" * 40, "b" * 64),
            ("v1.2.3", "a" * 7, "b" * 64),
            ("../v1.2.3", "a" * 40, "b" * 64),
            ("v1.2.3", "a" * 40, "b" * 63),
        ]:
            with self.assertRaises(UpdateError):
                parse_release(version, source, digest)


    def test_reject_wrong_digest_before_provenance_or_service_actions(self):
        def download(*args, **kwargs):
            (Path(args[args.index("--dir") + 1]) / "ap-runner-linux-x86_64").write_bytes(b"unexpected")
        with patch("native_update.run", side_effect=download) as command:
            with self.assertRaisesRegex(UpdateError, "approved SHA-256"):
                fetch_release(self.root, "v1.2.3", "a" * 40, "0" * 64)
            self.assertEqual(command.call_count, 1)
        self.assertEqual(self.current.resolve(), self.old)
        self.unit.drain.assert_not_called()

    def test_require_current_invocation_clean_exit_and_drain_record(self):
        clean = {"ActiveState": "active", "SubState": "exited", "Result": "success", "MainPID": "0",
                 "ExecMainCode": "1", "ExecMainStatus": "0"}
        invocation = "f" * 32
        with patch("native_update.run", return_value=""):
            with self.assertRaisesRegex(UpdateError, "No clean drain record"):
                NativeUnit.require_drained(clean, invocation, "555")
        with patch("native_update.run", return_value="Acknowledged receipts: 1; drained: true.") as command:
            NativeUnit.require_drained(clean, invocation, "555")
            self.assertIn(f"_SYSTEMD_INVOCATION_ID={invocation}", command.call_args.args)
            self.assertIn("_PID=555", command.call_args.args)
        with patch("native_update.run") as command:
            with self.assertRaisesRegex(UpdateError, "did not exit cleanly"):
                NativeUnit.require_drained(clean | {"ExecMainStatus": "1"}, invocation, "555")
            command.assert_not_called()
