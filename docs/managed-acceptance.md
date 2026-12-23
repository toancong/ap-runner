# Managed execution acceptance

Treat the three layers independently: normal automated tests verify admission,
contract, lifecycle, adapter parsing and policy with synthetic inputs. Real Linux
tests exercise actual isolation and cleanup. Live provider tests spend quota and
require the operator's own supported account. A skipped test is not a pass.

Build on a trusted checkout and provision a disposable Linux host before running
real tests. See [setup](managed-setup.md) for installing the binary, preparing an
offline default profile and integrating locally installed CLI executables.

## Automated (no real account)

```sh
cargo test --locked --all-targets
cargo build --locked --release --bin ap-runner
python3 -m unittest discover -s deploy -p 'test_*.py'
python3 -m unittest discover -s tests -p 'test_*.py'
```

Use the pinned `jsonschema` test dependency from CI. The default test run also
compiles real acceptance tests but does not execute them.

## Real Linux runtime

On a disposable host, run the existing real network and filesystem tests with the documented trusted
NsJail, non-root user, nftables, static BusyBox, slirp4netns and TUN prerequisites.
Run the lifecycle tests with the dedicated service identity and a root-provisioned
`default` offline policy. Do not change production network policy for a test.

```sh
cargo test --locked --lib managed_jail::tests::real_nsjail_workspace_and_host_boundary -- --ignored --exact
cargo test --locked --lib managed_network::tests::real_ -- --ignored --skip real_proxy_egress_enforcement
# From a checkout accessible to the service user, build the unit test binary:
cargo test --locked --lib --no-run --message-format=json > /tmp/runner-acceptance-build.jsonl
export TEST_BIN=$(python3 -c 'import json,sys; print(next(x["executable"] for x in map(json.loads,sys.stdin) if x.get("reason")=="compiler-artifact" and x.get("executable") and x["profile"]["test"]))' < /tmp/runner-acceptance-build.jsonl)
sudo install -m 0755 "$TEST_BIN" /tmp/runner-runtime-tests
for case in real_managed_deadline_stops_descendants real_managed_lease_stop_cancels_descendants real_managed_shell_failure_and_kernel_deadline real_managed_runner_crash_recovery; do
  sudo -u ap-runner -- /tmp/runner-runtime-tests --ignored --exact "managed_jail::lifecycle_runtime::$case" || exit 1
done
```

The production native unit uses a private temporary filesystem and explicit
mixed control-group termination (TERM to the main process for drain, forced KILL for all remaining descendants at stop timeout). That bounds scratch/children cleanup on unit
stop, including a process crash followed by an operator restart. Outside the
unit, an abrupt launcher death is bounded by the jail lifetime; use private
scratch storage with an operator-managed lifecycle. The crash test intentionally
fails if background output continues after killing the parent process; do not
substitute clean future-drop tests for this test.

## Live acceptance

Use a disposable enrolled controller registration and a compatible model. For
an API job, configure a private local provider profile, explicit network policy,
then offer one exact JSON challenge on the controller. Run `controller-json-once`
with the matching local profile, driver and model. Verify the exact receipt's
provider, model, job identity and JSON proof; retry its delivery and verify no
second generation. The contract keeps business schema validation and promotion
with the controller.

For native CLI jobs first run Doctor without `--live-model` (no quota), then run
it with the chosen model. The paid workspace challenge checks native tool-based
result creation, not only the provider's final chat response. A locally verified
login is not a live readiness claim. A gateway check is never direct subscription
acceptance. Only use vendor-supported account modes, and never forward host
account directories, host keyrings or tokens to workspaces.

```sh
ar() { sudo -u ap-runner -- /usr/local/bin/ap-runner "$@"; }
ar doctor --mode cli_agent --driver "$DRIVER" --profile "$PROFILE"
ar doctor --mode cli_agent --driver "$DRIVER" --profile "$PROFILE" --online --live-model "$MODEL"
ar controller-json-once --state /var/lib/ap-runner --alias "$ALIAS" --profile "$PROFILE" --driver "$DRIVER" --model "$MODEL"
```

The explicit `tests/real_provider_acceptance.rs` cases are ignored by normal CI.
Run them individually with `cargo test --locked --test real_provider_acceptance
TEST_NAME -- --ignored --exact` as the service identity in an appropriately
accessible checkout; see the test file for required `RUNNER_ACCEPTANCE_*`
variables. Do not set real credentials in test logs or CI variables. The provider
account must already have been configured through its official local auth flow.
Checks that cannot run are acceptance pending, not successful.
