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
controller connectivity. Logs carry alias, opaque job/attempt IDs, driver and
stage for correlation; do not paste raw vendor output or credentials.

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

### Resumable native host and two-controller acceptance

Run the packaged `accept-ar.sh` and its adjacent `accept-ar.py` as the
operator. Do not run the whole tool as root. It uses the installed native
service identity and private state, prints a numbered 24-step summary,
and writes a private timestamped log and JSON report. It never installs
vendor CLIs, resets state, changes existing allowlists, replaces a
registration or restarts a live controller.

```sh
sudo -v
./deploy/accept-ar.sh --check-only --scope full \
  --alias-a controller-a --url-a https://a.example/runner/v1/ \
  --alias-b controller-b --url-b https://b.example/runner/v1/ \
  --profile coding --driver codex --online
```

Use actual controller health URLs (optional `--health-a` and
`--health-b`); an HTTP response alone is never a readiness claim.
Pass the reviewed full Runner commit using `--source` and its clean
checkout with `--source-dir` for a fresh build. Without these the tool
preserves an installed binary and records its embedded commit if present.
Specify controller checkout directories with `--source-a` and
`--source-b` to record their exact Git heads; these alone do not verify
the deployed versions. The default native binary is
`/usr/local/bin/ap-runner`; use `--binary /opt/ap-runner/current/ap-runner`
for the verified release updater layout. A mismatched active binary is
never overwritten; follow the existing drain-first native update
procedure. The tool identifies existing enrollment from structured
status and compares the stored controller URL privately. It does not
display credentials or require registration IDs.

To allow an installation, a new profile, a new registration, service start,
official login or one explicit live challenge, repeat the command with
`--apply` instead of `--check-only`. Each operation requests consent.
Use `--model` only if selecting an exact authorized live model; otherwise
the operator is asked when a live challenge is approved. Doctor's unchanged
runtime/model verification record is reused, not billed again. Missing
allowlists or mismatched enrollment are blockers rather than an instruction
to grant wildcard access. To resume safely, repeat the same options with
`--resume runner-acceptance/acceptance-<timestamp>.json`; current state
is rechecked and prior locked build evidence is reused only when the
reviewed checkout and executable digest still match. The exit status is
0 for GO in selected scope or 2 otherwise.

Controller-specific workflow and authorization checks are intentionally
not Runner business logic. The operator may supply a reviewed executable
with `--verifier /absolute/path/to/verifier`: after explicit confirmation,
it receives a step number and returns a JSON object containing status,
`evidence_verified`, and nonempty observations. The tool reports operator
verifier provenance, bounded typed observations and hashes, never arbitrary raw diagnostics.
With explicit `--verifier-read-only`, a reviewed read-only evidence verifier
can run in check-only mode and revalidate on resume. A previous PASS from a
non-read-only verifier is never replayed on resume. Without
such a verifier, workflow, artifacts, approval, cancellation, revocation
and restart are PENDING_MANUAL with a concrete next action. Never use a
verifier to perform destructive actions on live workloads or fake
acceptance. Such verifier evidence is distinct from Runner-native proof.
A report without those proofs is NO-GO, not an installation failure.
The built-in cross-controller test samples structured counts of actual
executing jobs in both aliases, not claims. To test capacity, start approved
test workloads in both controllers while the acceptance script is observing;
configured, effective and advertised capacity alone do not prove 4+2
parallel execution.

For real sandbox checks provide the service-readable exact managed test
binary and SHA-256 with `--managed-tests` and
`--managed-tests-sha256` and approve the disposable tests, or supply an exact reviewed clean checkout
with `--source-dir` and `--source` for the tool to build and stage the named
managed test executable itself. Use the
existing `acceptance.py` suite for additional Linux and provider
acceptance checks and record their separate evidence. The report never
calls a skipped or pending test PASS; it does not replace human
approval or technical review.
