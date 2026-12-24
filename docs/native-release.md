# Build once, update the native staging Runner

This single-host rehearsal runs the bounded **API JSON** worker as a native systemd
unit. It does not need Docker, Cargo, or a build on the deployment host.
A Git pull request builds/tests and retains an Actions artifact; it **does not**
publish a release. An approved version tag on reviewed main history builds once,
runs the executable smoke, and publishes that same executable with SHA256SUMS and
GitHub-hosted build provenance. Set repository rules restricting version tags to
release maintainers before enabling releases. Never create a tag as part of a
rehearsal. Do not use a PR artifact as an approved release.

## Prepare a disposable native target

- Use a dedicated staging Linux x86_64 machine with systemd, Python 3.11+,
  readelf, and a current authenticated GitHub CLI. Check that
  `gh attestation verify --help` includes `--signer-workflow`, `--source-ref`,
  `--source-digest`, and `--deny-self-hosted-runners`. Never substitute an
  unverified checksum for provenance. Use a staging controller, synthetic jobs,
  and an independently scoped API provider. Configure no CLI jobs on this unit.
- From a trusted reviewed copy of this repository, install
  `deploy/native_update.py` as a root-owned operator script and
  `deploy/ap-runner-native.service` under the systemd unit directory. Create a
  dedicated non-login `ap-runner` system user/group, and initialize
  `/var/lib/ap-runner` owner `ap-runner:ap-runner`, mode 0700. Create root-owned
  mode-0600 `/etc/ap-runner/native.env` with RUNNER_ALIAS, RUNNER_PROFILE,
  RUNNER_DRIVER and RUNNER_MODEL. Reload the unit files, but do not start or
  enable the unit yet. The Runner user must not be able to modify release files,
  the updater, unit, or its environment.
- In a server (not container) terminal, an operator runs the script with
  `prepare --tag TAG --commit FULL_SOURCE_SHA --sha256 APPROVED_BINARY_SHA256`.
  The commit and SHA-256 must match the reviewed build promoted from CI.
  The script downloads only the named binary, verifies its exact approved
  digest plus the signed repository/workflow/tag/source identity, and checks the
  host architecture and glibc. It makes no service changes in prepare mode.
- Use the resulting `/opt/ap-runner/releases/TAG/ap-runner` as the dedicated
  Runner user to initialize/enroll that state and configure the selected
  API provider, with the same state, alias and stdin rules as in
  [the staging runbook](deployment.md). Then run the script again with
  `install` and the same tag, commit and SHA-256. This checks the authenticated
  heartbeat in ExecStartPre and verifies the actual main process binary.
  Supply a synthetic API job and check its accepted result separately.
  A bounded worker that exits when idle is expected, not a failed daemon.
  The unit remains `active (exited)` so systemd retains its exit evidence;
  that state has no running worker and is not a readiness signal.

## Upgrade a running, attended rehearsal

Use the same script with `upgrade` and the approved new tag, commit and digest.
One upgrade at a time; it sends SIGTERM only to the active main process and
waits for a successful exit and that invocation's explicit drained output.
It clears the unit only after the main process has exited. It does not
force-kill or stop a still-running worker at timeout. If drain cannot be
proven, the selected binary does not change. An in-flight poll may already
have a claim when it receives the signal; the worker settles it before exit.
On timeout, leave the previous release selected and verify the resulting
service state; the original worker may still finish its drain later. A second
`upgrade` intentionally refuses an `active (exited)` unit; a missing PID is
not proof of drain. Review the previous invocation's journal and reconcile
its claim and receipts with the controller before trying again. If the old
worker is confirmed stopped and its state is settled, keep `current` pointed
at the old release, clear the exited unit and start that same release.
Retry the upgrade while it is running. If work is still unsettled, stop here
and do not clear state or force-stop a drain that may yet complete.

After a clean drain, selection is atomic. The existing enrollment and receipt
state stays in place. Automatic rollback is opt-in with
`--rollback-compatible-with OLD_TAG`, only after reviewing state compatibility
for this version pair. If the new process may have taken work, it must also
drain or be proven to have failed before starting. Otherwise rollback is
refused for operator reconciliation. Keep the state and receipts; do not
re-enroll or reset state. A failed initial install has no previous binary and
needs operator review.

## What to accept on a real host

- Verify the exact approved artifact is reused, and another digest/source is rejected
  before signaling the old service.
- With a slow synthetic API job in flight, observe one acknowledged receipt and no
  additional claim after the signal, then verify the new process path and heartbeat.
- Exercise drain timeout and reviewed rollback with disposable state and no provider secrets.
- Coolify Server Terminal can invoke this procedure without packaging the Runner
  into a Coolify Application. The experimental automated host-command path is
  not enabled by default. The native unit uses the same continuous single-registration polling loop; a failed process restarts without replaying a started uncertain attempt. Runtime sandbox and provider acceptance remain separate; this does not certify multi-job or multi-controller execution.

The shipped service waits up to 3720 seconds for stop and upgrade drain,
covering the maximum 3600-second renewable JSON job plus settlement time.
For a shorter operational window, set `--max-timeout-seconds` in a reviewed
service override and adjust the stop/drain budgets together. An updater that
cannot verify drain still aborts without replacing the selected binary.
