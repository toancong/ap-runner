import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from acceptance import evidence_result


class AcceptanceReportTest(unittest.TestCase):
    def test_exact_case_cannot_pass_with_no_test_run_or_secret_output(self):
        report=evidence_result([sys.executable,"-c","print('secret body')"],None,os.environ,5,True)
        self.assertEqual(report["status"],"FAIL")
        self.assertNotIn("secret",str(report))
        report=evidence_result([sys.executable,"-c","print('test result: ok. 1 passed; 0 failed; 0 ignored;')"],None,os.environ,5,True)
        self.assertEqual(report["status"],"PASS")
        self.assertEqual(report["rust_results"],[{"passed":1,"ignored":0}])

    def test_selected_live_case_requires_explicit_live_approval(self):
        with tempfile.TemporaryDirectory() as tmp:
            report=Path(tmp)/"report.json"
            run=subprocess.run([sys.executable,str(Path(__file__).with_name("acceptance.py")),
                "--source","a"*40,"--case","provider.codex-live","--output",str(report)],
                capture_output=True)
            self.assertNotEqual(run.returncode,0)
            self.assertFalse(report.exists())
            self.assertIn(b"require --live",run.stderr)

    def test_default_no_source_creates_not_run_record_only(self):
        with tempfile.TemporaryDirectory() as tmp:
            report=Path(tmp)/"report.json"
            run=subprocess.run([sys.executable,str(Path(__file__).with_name("acceptance.py")),
                "--source","a"*40,"--output",str(report)],capture_output=True)
            self.assertEqual(run.returncode,0)
            import json
            value=json.loads(report.read_text())
            self.assertFalse(value["exact_checkout"])
            self.assertTrue(all(row["status"]=="NOT RUN" for row in value["cases"].values()))
            self.assertEqual(report.stat().st_mode & 0o077,0)
