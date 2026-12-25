# Execution concurrency and acceptance

The daemon retains one supervisor and independent slots per controller alias.
No global scheduler or spare-capacity transfer exists. Each worker reserves its
eligible credential scope before poll, then validates the returned descriptor
and live operator profile policy, renews its own lease, executes under the
existing deadline and sandbox, settles the durable receipt, and releases the
reservation before receipt delivery. Shared session refresh serializes only
one alias's credential rotation; it does not enclose model execution. Duplicate
job identity retains the per-attempt fence. State lock guards explicitly unlock
on drop even if a concurrent subprocess fork temporarily inherited a descriptor.

| Execution | Safe software ceiling |
| --- | --- |
| API, immutable per-job credential snapshot and private scratch | alias capacity |
| CLI gateway with an explicitly approved ephemeral home | alias capacity |
| Direct native subscription with unknown account identity | one per driver |
| Direct native subscriptions with operator-proven distinct account groups | one per group |

An operator may explicitly map independent account profiles in the existing
root-owned `/etc/ap-runner/cli-account-groups.json` (profile ID to opaque account
group). Profiles sharing a native account must use the same group; unknown
profiles conflict with all explicit groups of that driver. Different vendors do
not contend on that unknown-driver lock. The global shared configuration guard
protects managed setup/version updates; operator auth mutation takes its account
guard. No provider credential is inspected or cloned to infer account identity.

Do not equate a vendor's support for parallel sessions with a safe way to share
a mutable subscription home across independently jailed processes. For example,
[Codex v0.180.0 auth manager](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/login/src/auth/manager.rs)
uses an in-process refresh semaphore around token rotation; it does not prove
cross-process exclusion for the same saved OAuth token. [Claude Code parallel
sessions](https://code.claude.com/docs/en/how-claude-code-works) use different
working directories; this is not evidence of credential-refresh protection and
managed-home isolation across distinct sandboxes. For AGY, dedicated keyring and
native boundary verification remain required. No unsupported auth export, shared
harness, credential broker, or unsandboxed fallback is introduced. Same native
subscription concurrency is not advertised until its vendor-managed isolation
and refresh contract is established. Model-level local verification records can
cover multiple exact models; changes to the installed binary, policy or runtime
invalidate those receipts.

## Verification

```sh
cargo test --locked --all-targets
cargo test --locked --lib controller::daemon_tests
cargo test --locked --lib isolated_cli_sessions_overlap_and_exclude_mutation
python3 -m unittest discover -s deploy -p 'test_*.py'
python3 -m unittest discover -s tests -p 'test_*.py'
```

The six-job daemon regression uses two actual loopback controller endpoints and
six independent controlled child processes that block on private input, all
started before the first receipt. It checks 4+2 executing counts, no borrowed
slots, scoped admission, then six successful receipts. Another fixture verifies
two aliases sharing a serial native account actually poll only once until the
process exits. The process fixture also exercises isolated gateway-session and
independent-account locking without vendor credentials. These are deterministic
software regressions, not live vendor or NsJail acceptance.

On a dedicated Linux host, first run the existing managed sandbox acceptance
suite and the real provider acceptance commands in the deployment guide. Enroll
two compatible controllers, grant only the approved integrated profiles,
configure 4 and 2 slots, and run at least six independent tasks whose duration
is long enough to overlap. Observe Claimed vs Executing in `ar status`, verify
provider execution timestamps and isolated workspace artifacts, cancel one job,
and re-register one alias while the other runs. Confirm receipt IDs and effects
once, and compare observed controller active counts with the advertised capacity.
For a serial native account, verify the second alias does not claim while busy.
Repeat with separate accounts and optional scope-aware transport. Do not infer
live acceptance from a synthetic fixture or heartbeat alone.


For a reproducible live observer, set `RUNNER_ACCEPTANCE_STATE` and
`RUNNER_ACCEPTANCE_CONCURRENT_JOBS` to a JSON list of two objects
`{"alias":"controller-a","jobs":[{"job_key":"fresh-job","proof":"random-challenge"},...]}`
with exactly four and two fresh jobs respectively. Use dedicated aliases with no
other queued work. Start the observer *before* the daemon claims work:

```sh
cargo test --locked --test real_provider_acceptance live_concurrent_controller_jobs -- --ignored --exact
```

It verifies the production observed execution counts and six exact fresh JSON
proofs, rather than merely admissions; keep real provider timestamps and
workspace isolation evidence separately. No live credentials are used by
ordinary automated tests.
