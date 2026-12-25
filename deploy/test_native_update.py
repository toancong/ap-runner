import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

from native_update import DRAIN_LINE, NativeUnit, UpdateError, activate, fetch_release, parse_release, validate_transition, state_contract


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

    def test_new_and_previous_drain_markers_are_exact(self):
        import re
        self.assertIsNotNone(re.fullmatch(DRAIN_LINE, "Runner drained."))
        self.assertIsNotNone(re.fullmatch(DRAIN_LINE, "Acknowledged receipts: 42; drained: true."))
        for marker in ("Runner drained", "Runner drained. failed", "Worker Runner drained.", "Acknowledged receipts: 0; drained: false."):
            self.assertIsNone(re.fullmatch(DRAIN_LINE, marker))

    def test_migrate_unit_only_after_draining_old_daemon_and_before_selecting_new_binary(self):
        order = []
        self.unit.drain.side_effect = lambda: order.append("drain")
        def migrate(binary, stable):
            self.assertEqual(self.current.resolve(), self.old)
            self.assertEqual(binary, self.new / "ap-runner")
            self.assertEqual(stable, self.current / "ap-runner")
            self.assertEqual(order, ["drain"])
            order.append("migrate")
        self.unit.migrate.side_effect = migrate
        self.unit.start.side_effect = lambda path: order.append("start")
        activate(self.current, self.new, self.unit, None, migrate_unit=True)
        self.assertEqual(order, ["drain", "migrate", "start"])
        self.assertEqual(self.current.resolve(), self.new)

    def test_failed_unit_migration_does_not_select_new_binary_or_restart_old_worker(self):
        self.unit.migrate.side_effect = UpdateError("unit migration failed")
        with self.assertRaisesRegex(UpdateError, "unit migration"):
            activate(self.current, self.new, self.unit, None, migrate_unit=True)
        self.assertEqual(self.current.resolve(), self.old)
        self.unit.start.assert_not_called()

    def test_migration_refuses_automatic_rollback_to_old_entrypoint_before_draining(self):
        with self.assertRaisesRegex(UpdateError, "rollback"):
            activate(self.current, self.new, self.unit, self.old.name, migrate_unit=True)
        self.unit.drain.assert_not_called()

    def test_state_compatibility_is_bidirectional_for_automatic_rollback(self):
        v1={"minimum_read":1,"maximum_read":1,"write":1}
        v2={"minimum_read":1,"maximum_read":2,"write":2}
        with patch("native_update.verify_installed_release"), patch("native_update.state_contract",side_effect=[v1,v2]):
            validate_transition(self.old,self.new)
        with patch("native_update.verify_installed_release"), patch("native_update.state_contract",side_effect=[v1,v2]):
            with self.assertRaisesRegex(UpdateError,"automatic rollback forbidden"):
                validate_transition(self.old,self.new,rollback=True)
        with patch("native_update.verify_installed_release"), patch("native_update.state_contract",side_effect=[v2,v1]):
            with self.assertRaisesRegex(UpdateError,"cannot read"):
                validate_transition(self.old,self.new)

    def test_legacy_unknown_requires_reviewed_one_way_upgrade(self):
        v2={"minimum_read":1,"maximum_read":2,"write":2}
        with patch("native_update.verify_installed_release"), patch("native_update.state_contract",side_effect=[None,v2]):
            with self.assertRaisesRegex(UpdateError,"Legacy state compatibility"):
                validate_transition(self.old,self.new)
        with patch("native_update.verify_installed_release"), patch("native_update.state_contract",side_effect=[None,v2]):
            validate_transition(self.old,self.new,legacy_approved=True)
        with patch("native_update.verify_installed_release"), patch("native_update.state_contract",side_effect=[None,v2]):
            with self.assertRaisesRegex(UpdateError,"automatic rollback"):
                validate_transition(self.old,self.new,legacy_approved=True,rollback=True)

    def test_state_contract_rejects_unknown_or_impossible_format(self):
        with patch("native_update.run",return_value='{"minimum_read":1,"maximum_read":2,"write":3}'):
            self.assertIsNone(state_contract(self.new/"ap-runner"))
        with patch("native_update.run",return_value='{"minimum_read":1,"maximum_read":2,"write":2}'):
            self.assertEqual(state_contract(self.new/"ap-runner")["write"],2)
