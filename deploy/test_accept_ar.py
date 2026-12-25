import importlib.util
import json
import os
import subprocess
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch
from types import SimpleNamespace

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("accept_ar", HERE / "accept-ar.py")
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)


class AcceptanceDriverTests(unittest.TestCase):
    def row(self):
        return {"registration": "enrolled", "credential_state": "refresh_not_expired",
                "configured_capacity": 4, "effective_capacity": 4, "advertised_capacity": 4,
                "last_heartbeat_at": 1000, "connection": "connected", "executing": 0}

    def test_legacy_null_stale_or_limited_is_not_pass(self):
        for update in ({"connection":"connected_legacy","effective_capacity":1,"advertised_capacity":None},
                       {"last_heartbeat_at":0}, {"advertised_capacity":None},
                       {"configured_capacity":2}, {"effective_capacity":2,"advertised_capacity":2},
                       {"credential_state":"expired"}, {"advertised_capacity":5},
                       {"connection":"provider_unavailable"}):
            row = dict(self.row(), **update)
            self.assertEqual(mod.capacity_verdict(row, 4, 1000)[0], "BLOCKED")
        result = mod.capacity_verdict(self.row(), 4, 1000)
        self.assertEqual(result[0], "PASS")
        self.assertEqual(result[2]["executing"], 0)
        self.assertNotIn("registration_id", result[2])

    def test_credentials_cannot_be_in_urls(self):
        for url in ("https://x:secret@example.org/", "https://example.org/?token=secret",
                    "http://example.org/", "https://example.org/#secret"):
            with self.assertRaises(ValueError):
                mod.clean_url(url)
        self.assertEqual(mod.clean_url("http://localhost:12345/runner/v1/"),
                         "http://localhost:12345/runner/v1/")

    def test_raw_credentials_never_enter_result_evidence(self):
        rc, raw, evidence = mod.command(["python3", "-c", "import sys; print('secret-token'); print('secret-key', file=sys.stderr)"])
        self.assertEqual(rc, 0)
        self.assertIn(b"secret-token", raw)
        self.assertNotIn("secret-token", json.dumps(evidence))
        self.assertNotIn("secret-key", json.dumps(evidence))

    def test_entrypoint_check_only_complete_report_and_resume_no_mutation(self):
        with tempfile.TemporaryDirectory() as folder:
            cmd = [str(HERE / "accept-ar.sh"), "--check-only", "--scope", "runner",
                   "--output", folder, "--binary", str(Path(folder)/"missing"),
                   "--state", str(Path(folder)/"missing-state"), "--wait", "0"]
            result = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=30)
            self.assertEqual(result.returncode, 2, result.stderr)
            report = next(Path(folder).glob("*.json"))
            data = json.loads(report.read_text())
            self.assertEqual(len(data["steps"]), 24)
            self.assertEqual(data["verdict"], "NO-GO")
            self.assertEqual(data["steps"]["7"]["status"], "SKIPPED")
            self.assertEqual(data["steps"]["3"]["status"], "BLOCKED")
            self.assertEqual(report.stat().st_mode & 0o077, 0)
            self.assertFalse((Path(folder)/"missing-state").exists())
            rerun = subprocess.run(cmd+["--resume",str(report)], capture_output=True, timeout=30)
            self.assertEqual(rerun.returncode, 2)
            reports = sorted(Path(folder).glob("*.json"))
            self.assertEqual(len(reports), 2)
            self.assertIn("resumed_from_sha256", json.loads(reports[-1].read_text()))
            self.assertEqual(json.loads(reports[-1].read_text())["verdict"], "NO-GO")

    def test_legacy_heartbeat_retries_until_fresh_capacity(self):
        run = mod.Run.__new__(mod.Run)
        run.aliases = [("one", None, None, 4, None)]
        run.args = SimpleNamespace(wait=20)
        rows = [dict(self.row(), connection="connected_legacy",effective_capacity=1,advertised_capacity=None),
                dict(self.row(), last_heartbeat_at=int(time.time()))]
        run.observe=lambda:None
        run.row=lambda _:rows.pop(0)
        with patch.object(mod.time,"sleep"):
            state,_,_=run.heartbeat(0)
        self.assertEqual(state,"PASS")
        self.assertFalse(rows)

    def test_verifier_resume_never_replays_untrusted_mutating_verifier(self):
        run=mod.Run.__new__(mod.Run)
        run.args=SimpleNamespace(verifier="/not-run",verifier_read_only=False)
        run.previous={"steps":{"10":{"status":"PASS","evidence":{"receipt":"opaque"}}}}
        with patch.object(mod,"command") as command:
            result=run.external(10)
        self.assertEqual(result[0],"PENDING_MANUAL")
        command.assert_not_called()

    def test_readonly_verifier_revalidates_and_sanitizes(self):
        run=mod.Run.__new__(mod.Run)
        run.args=SimpleNamespace(verifier="/bin/true",verifier_read_only=True,verifier_timeout=30)
        run.previous={"steps":{"10":{"status":"PASS"}}}
        response={"status":"PASS","evidence_verified":True,"observations":{"checked_count":2,"id":"private-token"}}
        with patch.object(mod,"command", return_value=(0,json.dumps(response).encode(),{})):
            state,_,evidence=run.external(10)
        self.assertEqual(state,"PASS")
        self.assertEqual(evidence["observations"]["checked_count"],2)
        self.assertNotIn("private-token",json.dumps(evidence))
        self.assertEqual(evidence["observations"]["id_sha256"],mod.digest(b"private-token"))

    def test_help_and_reject_unsafe_flags(self):
        result = subprocess.run([str(HERE/"accept-ar.sh"), "--help"], capture_output=True)
        self.assertEqual(result.returncode, 0)
        self.assertIn(b"--check-only",result.stdout)
        result = subprocess.run([str(HERE/"accept-ar.sh"), "--check-only","--apply"], capture_output=True)
        self.assertEqual(result.returncode, 2)


if __name__ == "__main__":
    unittest.main()
