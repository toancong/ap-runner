"""Test the operator entrypoint with controlled command fixtures, never real root."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
import unittest

SCRIPT = Path(__file__).with_name("accept-ar.sh").resolve()


class SelfAcceptanceTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.state = self.root / "state"
        self.state.mkdir()
        self.runner = self.bin / "fixture-runner"
        self.log = self.root / "commands"
        self.env = dict(os.environ, PATH=str(self.bin)+":"+os.environ["PATH"],
                        FIXTURE_RUNNER=str(self.runner), FIXTURE_COMMAND_LOG=str(self.log),
                        FIXTURE_STATUS=str(self.root/"status.json"),XDG_STATE_HOME=str(self.root/"reports"))
        self.write("sudo", """#!/usr/bin/env bash
printf '%s\n' "$*" >> "$FIXTURE_COMMAND_LOG"
[[ $1 == -n ]] && shift
case "$1" in
  -u) shift 3; exec "$@" ;;
  true|test) exit 0 ;;
  readlink) printf '%s\n' "$FIXTURE_RUNNER" ;;
  *) exit 9 ;;
esac
""")
        self.write("systemctl", "#!/usr/bin/env bash\n[[ $1 == cat || $1 == is-active ]]\n")
        self.write("id", "#!/usr/bin/env bash\nif [[ $1 == -u ]]; then echo 1000; else echo fixture; fi\n")
        self.write("nsjail", "#!/usr/bin/env bash\nexit 0\n")
        self.write("fixture-runner", """#!/usr/bin/env bash
printf 'runner %s\n' "$*" >> "$FIXTURE_COMMAND_LOG"
case "$1" in
 status) cat "$FIXTURE_STATUS" ;;
 discover) printf '%s\n' '[{"name":"fixture-cli","installed":true,"executable":"/usr/bin/fixture"}]' ;;
 doctor)
   printf '%s\n' 'Runtime / Sandbox: executable; NsJail workspace read/write and host marker checks passed.'
   printf '%s\n' 'Installed / Discovered / Configured / Compatible: staged in-jail CLI version verified.'
   printf '%s\n' 'Authenticated locally; official account status verified (not proof of live execution).'
   printf '%s\n' 'Previously verified native models for unchanged runtime: ["fixture-model"]'
   printf '%s\n' 'HTTP raw diagnostics containing credential=DO-NOT-LOG' >&2
   ;;
 *) exit 9 ;;
esac
""")
        self.rows = [
            {"alias":"controller-one","registration":"enrolled","credential_state":"refresh_not_expired",
             "connection":"connected","last_heartbeat_at":int(time.time()),"configured_capacity":4,
             "effective_capacity":4,"advertised_capacity":4,"executing":1,"capacity_limitation":"none_observed",
             "registration_id":"secret-registration-id","providers":[{"authorized":True,"profile":"fixture-profile","driver":"fixture-cli","model_policy":"fixture-model"}]},
            {"alias":"controller-two","registration":"enrolled","credential_state":"refresh_not_expired",
             "connection":"connected","last_heartbeat_at":int(time.time()),"configured_capacity":2,
             "effective_capacity":2,"advertised_capacity":2,"executing":1,"capacity_limitation":"none_observed",
             "registration_id":"secret-registration-id","providers":[{"authorized":True,"profile":"fixture-profile","driver":"fixture-cli","model_policy":"fixture-model"}]},
        ]

    def write(self, name, content):
        path = self.bin / name
        path.write_text(content)
        path.chmod(0o755)

    def run_script(self, *args):
        (self.root/"status.json").write_text(json.dumps({
            "daemon_running":True,"daemon_pid":77,"build_commit":"a"*40,
            "controllers":self.rows,"integrated_profiles":[{"profile":"fixture-profile","driver":"fixture-cli"}],
            "access_token":"DO-NOT-LOG"}))
        return subprocess.run([str(SCRIPT),"--check-only","--binary",str(self.runner),
                               "--state",str(self.state),"--wait","0",*args],
                              env=self.env,cwd=self.root,capture_output=True,text=True,timeout=20)

    def test_readonly_existing_setup_auth_and_model_no_mutation(self):
        result=self.run_script("--live-model","fixture-model")
        self.assertEqual(result.returncode,0,result.stdout+result.stderr)
        self.assertIn("previous unchanged runtime/model verification reused",result.stdout)
        self.assertIn("4/4/4",result.stdout)
        self.assertIn("2/2/2",result.stdout)
        self.assertIn("2 aliases executing",result.stdout)
        self.assertNotIn("DO-NOT-LOG",result.stdout+result.stderr)
        self.assertNotIn("secret-registration-id",result.stdout+result.stderr)
        actions=self.log.read_text()
        self.assertNotIn("runner register",actions)
        self.assertNotIn("runner configure",actions)
        self.assertNotIn("runner cli-auth",actions)
        self.assertNotIn("--live-model",actions)
        self.assertNotIn("runner setup",actions)
        report=next(self.root.glob("reports/ap-runner/self-acceptance/ar-self-acceptance.*/report.log"))
        self.assertEqual(report.stat().st_mode & 0o077,0)

    def test_legacy_heartbeat_unknown_capacity_is_blocked(self):
        self.rows[0].update(connection="connected_legacy",effective_capacity=1,advertised_capacity=None)
        result=self.run_script()
        self.assertEqual(result.returncode,2)
        self.assertIn("4/1/unknown",result.stdout)
        self.assertIn("Legacy heartbeat is not capacity-aware",result.stdout)
        self.assertNotIn("PASS | Alias controller-one",result.stdout)

    def test_stale_heartbeat_is_not_pass(self):
        self.rows[1]["last_heartbeat_at"]=0
        result=self.run_script()
        self.assertEqual(result.returncode,2)
        self.assertIn("BLOCKED | Alias controller-two",result.stdout)

    def test_mismatched_binary_source_is_not_overwritten(self):
        result=self.run_script("--source","b"*40)
        self.assertEqual(result.returncode,2)
        self.assertIn("existing revision differs",result.stdout)
        self.assertNotIn("install -D",self.log.read_text())

    def test_no_automatic_grants_and_invalid_options(self):
        result=self.run_script("--grant-alias","controller-one","--grant-model","fixture-model")
        self.assertEqual(result.returncode,2)
        result=self.run_script("--register","controller-one","--url","https://user:password@controller.test/runner/v1/")
        self.assertEqual(result.returncode,2)
        self.assertNotIn("password",result.stdout+result.stderr)

    def test_existing_exact_grant_is_not_reconfigured(self):
        self.rows[0]["providers"]=[{"authorized":True,"profile":"fixture-profile","driver":"fixture-cli","model_policy":"fixture-model"}]
        result=self.run_script("--profile","fixture-profile","--driver","fixture-cli","--grant-alias","controller-one","--grant-model","fixture-model")
        self.assertEqual(result.returncode,0,result.stdout+result.stderr)
        self.assertIn("requested model already authorized",result.stdout)
        self.assertNotIn("runner configure",self.log.read_text())

    def test_requested_unavailable_profile_blocks_live(self):
        result=self.run_script("--profile","missing","--live-model","fixture-model")
        self.assertEqual(result.returncode,2)
        self.assertIn("no unique profile selected",result.stdout)

    def test_explicit_selected_model_unauthorized_is_not_overall_pass(self):
        self.rows[0]["providers"]=[{"authorized":True,"profile":"other","driver":"fixture-cli","model_policy":"other-model"}]
        result=self.run_script("--profile","fixture-profile","--driver","fixture-cli")
        self.assertEqual(result.returncode,2)
        self.assertIn("selected profile/model not authorized",result.stdout)
        self.assertIn("4/4/4",result.stdout)  # transport capacity remains separately observed

    def test_help_is_standalone(self):
        result=subprocess.run([str(SCRIPT),"--help"],capture_output=True,text=True)
        self.assertEqual(result.returncode,0)
        self.assertIn("--real-tests",result.stdout)
        self.assertIn("--grant-model",result.stdout)
