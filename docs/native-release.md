# Build once, update the native staging Runner

The verified release helper installs or updates one native systemd Runner on
Linux. It does not need Docker, Cargo, or a build on the deployment host.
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
  `deploy/native_update.py` as a root-owned operator script. In a server
  terminal, run `prepare --tag TAG --commit FULL_SOURCE_SHA --sha256 APPROVED_BINARY_SHA256`.
  The commit and SHA-256 must match the reviewed build promoted from CI.
  The script downloads only the named binary, verifies its exact approved
  digest plus the signed repository/workflow/tag/source identity, and checks the
  host architecture and glibc. It makes no service changes in prepare mode.
- Run `sudo /opt/ap-runner/releases/TAG/ap-runner setup` using the prepared
  binary; its default native unit selects the stable release link
  `/opt/ap-runner/current/ap-runner`. Setup
  prepares the host, the dedicated user and private state directory, and one
  controller-neutral service. It does not start or enable that service.
- Use the prepared binary as the dedicated Runner user to register aliases
  and configure local provider policies, with the same stdin rules as in
  [native deployment](deployment.md).
- Run the updater again with `install` and the approved tag, commit and digest.
  It verifies the actual main process binary and sustained service startup.
  Check each controller's status and authenticated heartbeat separately,
  followed by a synthetic job and its accepted receipt. Service startup alone
  is not provider or controller acceptance. The unit remains `active (exited)`
  after graceful shutdown so systemd can retain the exact invocation's drain
  evidence; this is not a running daemon.

The advanced reviewed helper is also available from the same revision; it
does not select the release or start the service:

```sh
sudo python3 -I deploy/managed_setup.py apply --install-service \
  --runner-binary /opt/ap-runner/current/ap-runner
```

The release also publishes the updater, acceptance helper and SHA256SUMS as individually
attested assets. Verify the approved digest and signed source/workflow/tag identity
of each helper before using it instead of a trusted reviewed checkout.

The unit is root-controlled; the Runner user must not be able to modify
release files, the updater, or the unit.

## Upgrade from a single-controller native service

Before starting the unified daemon for the first time, preserve the state
directory and map the old `RUNNER_ALIAS`, `RUNNER_PROFILE`,
`RUNNER_DRIVER`, and `RUNNER_MODEL` values to the existing alias with the
**prepared new binary**. Read just those non-secret settings manually from
the old root-owned unit environment; never source arbitrary files or copy
credentials. For example, substitute the actual values known to the operator:

```sh
sudo -u ap-runner -- /opt/ap-runner/releases/TAG/ap-runner configure \
  --state /var/lib/ap-runner --alias controller-a --capacity 1 \
  --profile existing-profile --driver openai-compatible --model "$MODEL"
```

Existing registrations, refresh credentials, provider profiles and local
outbox/evidence remain in the same private state. Do not re-enroll, erase
receipts, or reset state for this migration. Additional profile allowlists
from an attended loop can be imported using the new `configure --profiles-file`
option, using the same local exact profile/driver/model tuple format.
The unified service no longer reads the old alias-specific environment file. If a reviewed provider policy depends on process environment variables, preserve only those required settings through the operator-controlled systemd configuration; do not paste secrets into this migration or the unit template. Review custom systemd overrides; setup updates only the exact previously
shipped unit, not operator-authored modifications. During an attended maintenance window use the drain-first updater with
`upgrade --migrate-unit --tag TAG --commit FULL_SOURCE_SHA --sha256 APPROVED_BINARY_SHA256`.
Do not run unit-changing setup or restart the old executable before drain.
The updater proves the old invocation drained and stopped, then runs setup
from the reviewed new executable to replace the exact legacy unit, and only
then selects the new binary. If unit setup fails, the old release remains
selected and the service stays stopped; review the unit before restarting
anything. Automatic rollback is disabled for the entrypoint migration. Retain the old unit and
environment outside the updated unit until rollback compatibility has been
reviewed; an old release whose daemon only processes local jobs is not
compatible with a unified unit simply because its binary starts.

## Upgrade a running, attended rehearsal

Use the same script with `upgrade` and the approved new tag, commit and digest.
One upgrade at a time; it sends SIGTERM only to the active main process and
waits for a successful exit and that invocation's explicit drained output.
It clears the unit only after the main process has exited. The drain record may be either the old single-loop marker or the unified daemon marker; both are matched to the original invocation and PID. It does not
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

Before drain the updater checks both verified binary digests and the state reader/writer
contract. Re-prepare a prior binary from its original approved release if its verification
record is absent. If upgrading from a binary without the state-format command, review
the on-disk compatibility and explicitly use `--legacy-state-compatible` (one-way,
no automatic rollback). For a normal upgrade the destination must read the previous
format, and for rollback the prior binary must also read the destination format.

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
  not enabled by default. The native unit starts the single unified daemon. A process crash must preserve the original attempt evidence rather than replaying uncertain work. Exercise actual simultaneous controller jobs with different alias limits before promoting; the systemd drain fixture alone does not certify that runtime behaviour.

The shipped service waits up to 3720 seconds for stop and upgrade drain,
covering the maximum 3600-second renewable JSON job plus settlement time.
For a shorter operational window, review the operator job deadline and adjust the service stop/drain budgets together. Never cut off a still-running job merely to finish an update. An updater that
cannot verify drain still aborts without replacing the selected binary.
