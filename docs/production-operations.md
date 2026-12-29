# Production operations and acceptance

Use the single reviewed native binary, private service state and one daemon.
A successful installation or synthetic test is not live provider acceptance.

## Observe and diagnose

```sh
ar status
ar status --json
ar doctor
ar doctor --alias controller-a --profile coding --driver codex --mode cli_agent
# Explicit, billable, exact model verification; substitute an allowed model:
ar doctor --alias controller-a --profile coding --driver codex --mode cli_agent --live-model "$MODEL"
ar doctor --alias controller-a --profile inference --driver openai-compatible --mode api_inference
ar doctor --alias controller-a --profile inference --driver openai-compatible --mode api_inference --live-model "$MODEL"
```

The API challenge needs a locally configured credential. Lease-only profiles
must be verified through a real controller job. Doctor does not run inference
without an explicit mode and model. Native preflight checks the actual staged CLI
version and account status, and clearly distinguishes nested-sandbox checks from
live execution. Version changes invalidate the existing verification fingerprint.

Status is a point-in-time observation, not an admission promise: configured,
effective and advertised capacities may differ, and each alias has independent
capacity. The last successful heartbeat is not the time the status file was
refreshed. Claim, execution and artifact-transfer counts describe different
stages; they may overlap. Pending receipts, unsettled claims and unresolved
artifact attempts are read from durable state. Unavailable measurements remain
null. CPU is a short host sample; memory and disk are actual host observations,
not per-job usage. Service state and verified daemon uptime are distinct from
controller connectivity. An incomplete alias observation also makes the total
claimed count unknown rather than zero. Failure to publish an ephemeral local
status snapshot does not terminate already-admitted work. The daemon logs a
storage diagnostic and refreshes the snapshot when storage is available.
A connection failure reports the fixed
stage (session or heartbeat), reason and HTTP status when known; use them to
check the controller address/TLS, protocol revision, credential or controller
service, without exposing request/response bodies. A successful heartbeat clears
the connection failure; it still does not verify a provider.

If a durable outbox cannot be read, `recovery_unavailable` pauses fresh claims
for that alias while already-admitted workers and the other controllers continue.
The next heartbeat advertises only the admitted count. Retain the original
durable state and logs for investigation; do not reset registration or delete
unknown attempts to clear the blocker. Once the durable scan succeeds again,
the Runner refreshes capacity before resuming admission.

Logs carry alias, opaque job/attempt IDs, driver and stage for correlation; do
not paste raw vendor output or credentials.

## Release and recovery

Follow [verified native updates](native-release.md). The approved release
contains the same CI-built binary, setup/integration helpers, updater and
acceptance script, checksums and GitHub-hosted build attestations. Verify the
operator scripts' own approved SHA-256 and attestations before running them as
root. Package provenance is not a substitute for reviewing the source/tag.

The updater records verified release metadata, checks prior and destination
binary contents and their supported state formats before draining, and selects
the new release atomically. A previously prepared binary without the new
metadata receipt must be re-prepared from its original approved tag/commit/hash.
The first upgrade from a binary without a state-format command requires
explicit operator review and `--legacy-state-compatible`; it is one-way,
with no automatic rollback. Do not restore stale state over newly settled
jobs. Rollback on startup failure is explicit and requires both state format
directions to be readable plus a verified drain of the failed invocation.

For a planned reboot, verify the same service and alias configuration, enable
the unit explicitly with `sudo systemctl enable ap-runner-native.service`,
then on the disposable staging host reboot and verify readiness, registrations
and receipts. No reboot or release promotion is performed by the tests.

## Acceptance evidence

Run controlled tests on a clean reviewed checkout (pinned Rust and
`jsonschema==4.23.0` available):

```sh
SHA=$(git rev-parse HEAD)
python3 deploy/acceptance.py --source "$SHA" --source-dir "$PWD" --output implementation-evidence.json
```

For Linux and provider tests use the actual prerequisites and build commands in
[managed acceptance](managed-acceptance.md) and [runtime security](runtime-security.md).
Run the named test executable with the service identity, not a production account.
For example (use the paths/digest from the reviewed test build):

```sh
python3 deploy/acceptance.py --source "$SHA" \
  --managed-tests "$TEST_BIN" --managed-tests-sha256 "$TEST_SHA256" \
  --case security.workspace --case reliability.deadline --output linux-evidence.json
python3 deploy/acceptance.py --source "$SHA" \
  --runner /opt/ap-runner/current/ap-runner \
  --provider-tests "$PROVIDER_TEST_BIN" --provider-tests-sha256 "$PROVIDER_TEST_SHA256" \
  --live --case provider.codex-live --output provider-evidence.json
```

Use `--help` for all cases. The test executable hash proves the selected
bytes, not its build provenance; retain independent test-build provenance.
For provider cases the Runner's embedded build SHA must match the requested
source; this is separate from the executable digest and release attestation.
The JSON includes durations, verdicts and hashed diagnostic outputs, never raw
provider output. Manual and unselected acceptance cases remain NOT RUN. An
explicit selected case without prerequisites is BLOCKED, not PASS. Compare
actual controller completion, verified receipts, parallel execution overlap,
approval and authorization behavior on a disposable staging controller before
production promotion.

## Dependency hygiene

The pinned lockfile is checked with cargo-audit 0.23.0 against current RustSec
advisories in CI and before a tag is published. The reviewed baseline had no
reported vulnerabilities; RUSTSEC-2024-0449 marks the SDK's transitive
`unsafe-libyaml` dependency unmaintained (via deprecated `serde_yaml`).
This is recorded separately from vulnerabilities; remove it through a
reviewed SDK dependency update rather than silently replacing the pinned SDK.
Review any new advisory before release.

### Native setup and self-acceptance (optional operator script)

`deploy/accept-ar.sh`, also included in the native package, is a standalone
operator convenience script. It is **not** required by the daemon, the
contract, or any controller. Run it as the operator, never as root:

```sh
sudo -v
./deploy/accept-ar.sh --check-only
```

It discovers an existing native binary and configured profiles, uses the
native setup and status commands, calls Doctor as the dedicated service
user, examines each actual alias independently, and prints PASS, FAIL,
BLOCKED or SKIPPED. Its private random-suffixed report directory under the operator's XDG state
folder (outside the checked-out source)
contains a sanitized summary, not raw provider diagnostics, credentials or
enrollment tokens. An observed configured capacity is not advertised
capacity or proof of concurrent execution. Legacy single-claim heartbeat
or stale/unknown effective capacity is a blocker. Unrequested optional
tests remain SKIPPED; they are not evidence of live acceptance.

Rerun the same command after resolving a blocker. No checkpoint or business
workflow is stored or executed. For an existing healthy installation there
is no build, setup, login, registration or grant mutation. If an installed
binary differs from the approved `--source`, use the reviewed drain-first
[native updater](native-release.md) rather than replacing the binary or
resetting the state. When installing onto a new native host:

```sh
# Run from a reviewed clean checkout; the source SHA must be exact.
./deploy/accept-ar.sh --apply --source-dir "$PWD" --source "$(git rev-parse HEAD)"
```

The script prompts before building/installing, setup, starting a stopped
service, integrating a provider, login, explicit grant, registering an
alias or using a paid provider. It does not auto-install proprietary CLIs,
copy credentials, start a second daemon, grant wildcard permissions,
overwrite an installed binary or replace an existing registration.
Inspect installed CLIs using the built-in `discover` command.

To select a managed provider profile, use its actual names:
`--profile PROFILE --driver DRIVER --mode cli_agent` (or
`--mode api_inference`). With a unique integrated profile the script
selects it automatically. For a user-installed CLI not yet integrated,
provide its profile, driver and reviewed checkout and use
`--apply --integrate`. This calls the existing `managed_setup.py` from the
exact checkout; it validates the vendor executable and version/layout.
`--online` explicitly permits Internet only for a newly created profile,
or asks Doctor to verify the existing policy; it never rewrites a policy.
If a staged CLI is incompatible after a vendor update, follow the
[reviewed revalidation procedure](managed-setup.md). Authentication takes
place in a private official terminal flow, with no transcript persisted.

For a new generic controller, use `--apply --register NAME`. Optionally
provide the controller's actual `--url` and desired `--capacity`; otherwise
the existing register command prompts. Enrollment token is entered into
its masked prompt. The existing alias is checked, not replaced. Explicit
allowlist changes require `--grant-alias NAME --profile PROFILE --driver
DRIVER --grant-model MODEL` and consent; the current effective policy is
checked first and no change is made if the chosen model is already allowed.
Use the normal configure command for shared or advanced operator policies.
A paid local verification uses `--live-model MODEL` independently of grant
configuration and requires consent. Existing exact unchanged native model
verification evidence is reused, not billed again.

Use `--real-tests --apply --source-dir "$PWD" --source SHA` on a disposable
native test host. The script builds the named library test executable from
the exact checkout, stages it for the service identity, and invokes the
existing `acceptance.py` with its digest and the actual Linux workspace,
offline network, deadline, cancellation, shell failure and crash recovery
cases. The helper owns deadline/cleanup/result validation. The private
`runtime-evidence.json` records results and digests, not raw output. Do
not invoke these checks on a live controller workload. Optional paid
provider/real-controller acceptance is separate from automated Rust and
deployment CI. Run each controller's own acceptance procedure separately;
the Runner script checks the generic contract only.
