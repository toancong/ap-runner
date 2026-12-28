# Native deployment and controller operations

The native executable is installed once. One systemd service loads all local
controller bindings and their independent worker limits. No container engine,
database server, message broker, separate daemon per alias, or vendor CLI
distribution is needed. The old container example below remains an attended
protocol diagnostic, not a replacement for managed Linux setup.

## Install, register and start

On Ubuntu 24.04 or Debian 12/13, install the matching reviewed binary. See
[verified releases](native-release.md) for CI-built artifacts and
[managed setup](managed-setup.md) for supported host and sandbox prerequisites.

```sh
sudo install -D -m 0755 target/release/ap-runner /usr/local/bin/ap-runner
sudo /usr/local/bin/ap-runner setup
ar() { sudo -u ap-runner -- /usr/local/bin/ap-runner "$@"; }
ar register --alias controller-a --capacity 4
ar register --alias controller-b --capacity 2
```

Use the application's authorized, one-use registration token and a trusted
HTTPS base ending `/runner/v1/`. The two aliases may use the same URL if they
represent different registrations. Alias is a local label, not a credential.
Non-interactive enrollment accepts the one-use token on protected stdin:

```sh
ar register --alias controller-c --capacity 1 --url "$CONTROLLER_URL" < "$TOKEN_FILE"
```

Pipe a trusted secret reader or use a temporary operator-owned input file
with mode 0600, then remove it once consumed. Never put tokens in shell
arguments, environment variables, unit files, logs or the repository.

Install or configure each local provider using the existing provider/CLI
setup flow; CLI authentication is an operator action, not an enrollment
step. Discover and approve an existing profile once, rather than duplicating
provider configuration for every controller:

```sh
ar discover
ar configure --shared --profile coding                 # infer its driver, delegate model choice
ar configure --shared --profile narration --model "$MODEL_B"
ar configure --alias controller-b --profile narration --model "$MODEL_B"  # optional exclusive policy
ar configure --alias controller-b --inherit-shared      # opt back into shared policy
sudo /usr/local/bin/ap-runner start
ar status
ar doctor
sudo /usr/local/bin/ap-runner logs --alias controller-a
```

The shared allowlist is operator permission, not a provider registry. Adding a
profile by name explicitly authorizes it for aliases inheriting shared policy.
Omitting the model (or passing the literal quoted `'*'`) lets the controller
choose a concrete model under that profile; actual job admission and vendor
acceptance still apply. Use `--profiles-file` for an exact allowlist, including
an empty array to revoke all shared permissions or to deny all on one alias.
Existing aliases with explicit policies retain them; registrations created
before shared inheritance existed do not silently acquire new grants.
An independently installed/configured provider is discovered, not automatically
approved. CLI install/update/login are operator actions; no credential export.

Use a separate account for controllers requiring credential isolation. Alias
sharing is an explicit policy decision. API calls and ephemeral gateway
profiles have independent per-job workspaces/processes and may overlap up to
each alias's cap; no host credential is copied to a job home. Native subscription
profiles retain an account guard while a vendor may rotate credentials or
modify its managed home. An unknown account group serializes only its driver;
operator-confirmed independent account groups permit overlap. See
[concurrency verification](concurrency.md) for the vendor boundary.

The runner reserves credential groups before taking a lease, not after claim.
A controller advertising `scoped_poll: true` on heartbeat permits independent
workers to request specific reserved profiles, including separate native
accounts. For an older unfiltered controller, the runner must reserve every
possible CLI group before polling; if any group is serial, the safe effective
ceiling is one. This is not the default for a scope-aware controller. A legacy
controller rejecting nonzero capacity (HTTP 400/422) still receives zero-count
heartbeats and one-at-most polling. On account contention the advertised
capacity may be lower than the effective ceiling; no job is claimed to wait for
an account lock. The next heartbeat reports updated capacity.

Status reports configured capacity (operator upper bound), effective capacity
(profile and negotiated protocol ceiling), advertised capacity (last acknowledged
available-capacity sample, otherwise unverified), claimed jobs, and executing
jobs. A profile-less alias reports `needs_configuration`; a profile with no
configured sandbox/network or required model acceptance reports
`provider_unavailable`. Wires intentionally retain empty `providers`: discovery
or local prerequisites are not proof of authentication, model access, quota or
live verification. Doctor verifies local/provider status without claiming
execution success; explicit live acceptance is required for protected native
models where applicable. Re-register revoked credentials rather than reuse tokens.

The service may be enabled to start on boot with
`sudo systemctl enable ap-runner-native.service` after validation. Setup
does not enable, start or restart the daemon.

## Live configuration and re-registration

```sh
ar configure --alias controller-a --capacity 8
ar register --alias controller-b
ar unregister --alias controller-b
```

Capacity is an independent upper bound per alias; a reduction drains
existing work below the new limit without cancellation solely for capacity.
No alias borrows another's unused slots. When replacing a registration,
confirm the existing binding before entering the new one-use token. The
replacement must preserve the old binding if enrollment fails, and old
identity receipts must not be delivered using the new credentials. Revoke
the old registration on its issuing controller when appropriate; local
unregistration does not imply controller-side revocation. For explicit
non-interactive replacement of an existing alias, use
`register --alias controller-b --url "$CONTROLLER_URL" --replace < "$TOKEN_FILE"`;
non-interactive local removal requires `unregister --alias controller-b --yes`.
If the controller retains the public registration ID after revoking credentials, replacement accepts that ID only with a newer credential generation and a distinct refresh token. Ordinary session refresh may rotate tokens within the same controller revocation epoch; a lower generation or reused refresh token is rejected. Each replacement creates a new local incarnation, preserving other aliases and fencing old outboxes.

The command must wait for the alias lifecycle to quiesce before changing
identity; operators may revoke an old registration controller-side to fence
its active leases. The other alias remains active.

For an existing native service, see the state-preserving migration in
[verified releases](native-release.md). Do not delete private state, copy
credentials from another controller, or re-register just to restart.

## Attended container protocol check (legacy diagnostic)
Use this runbook for an attended staging check, not a production worker.
The container starts no listener, requires no host engine socket, and
exposes no ports. Its only deployed workload here is bounded API inference
with an operator-selected provider profile, driver, and model. It mounts
no code workspace and provides no general command or tool execution.
Enrollment, heartbeat and accepted inference are three separate checks.

## Prerequisites

- Linux with a rootless container engine and Compose v2/BuildKit, or Linux
  with the pinned Rust 1.100.1 toolchain for the native smoke check.
- A disposable HTTPS controller implementing Runner v1. The controller
  base ends in /runner/v1/ and its TLS certificate must be trusted. For a
  controlled deployment, allow outbound DNS and HTTPS only to the
  authorized controller and provider. Do not use host networking, disable
  TLS validation, or enable a proxy merely to make verification pass.
- A staging provider profile with a supported API driver and explicit
  model. Use separately scoped staging credentials. Have one bounded
  synthetic job and its expected output validation available on the
  controller. Do not feed either real user data or production credentials
  to the canary.

## Build and check the package

From the source root, select a reviewed source revision. The Dockerfile
builds with cargo --locked and verifies Rust 1.100.1. Before recording a
reproducible deployment, pin the two reviewed base image digests for the
target architecture using RUNNER_RUST_IMAGE and RUNNER_RUNTIME_IMAGE.
Default tags make local checking convenient but are not immutable.
Record the final image ID and inspect the resolved Compose configuration
before promoting the same binary.

~~~
dc() { docker compose --profile manual -p runner-staging -f deploy/compose.example.yml "$@"; }
dc config --quiet
dc build runner
dc run --no-deps --rm -T runner --help
dc run --no-deps --rm -T runner summary --state /var/lib/runner/state
~~~

The final image is a non-root distroless runtime. The example Compose
service additionally drops all capabilities and makes its root filesystem
read-only. A named volume holds the private state directory, including
registration, configured profiles, claim tickets, and receipts. The
summary check should pass on a fresh named volume without modifying its
ownership or permissions from the host. If it fails, inspect volume
initialization; do not switch to root, relax mode 0700, or mount the host
engine socket. Keep the old state volume for restarts and place it on
storage restricted to the staging operator.

## Configure and enroll deliberately

Place a provider profile JSON file **outside the build context**. For a
profile that references a credential in the transient process environment,
the profile itself should contain no key:

~~~json
{"driver":"openai-compatible","url":"https://provider.example.test/v1","key_env":"STAGING_PROVIDER_KEY"}
~~~

Use the actual authorized provider URL instead of the reserved example.
Select a non-secret environment variable name accepted by the Runner.
The sample uses STAGING_PROVIDER_KEY (the RUNNER_ prefix is reserved).
Use an absolute path to the
operator-readable, non-secret profile file. The file must also be
readable by UID 65532 as mapped by the rootless engine. An environment
credential can be inspected by a user who controls the engine; do not run
on a shared engine. A local native process can instead use a mode-0600
profile containing a staging credential.

~~~
dc run --no-deps --rm -T \
  -v "$PROFILE_FILE:/run/provider.json:ro" \
  runner configure-provider --state /var/lib/runner/state \
  --name staging-provider --file /run/provider.json
~~~

Set CONTROLLER_URL to the chosen HTTPS base. Pass its one-time enrollment
token only via stdin, for example from an ephemeral protected file
created by the operator or a secure secret reader. Never put the token in
the command line, environment, image, or Compose file. Remove any
operator-created temporary token file after consumption; do not commit it
or save it next to artifacts.

~~~
dc run --no-deps --rm -T runner controller-enroll \
  --state /var/lib/runner/state --alias staging --url "$CONTROLLER_URL" < "$TOKEN_FILE"
dc run --no-deps --rm -T runner controller-heartbeat \
  --state /var/lib/runner/state --alias staging
~~~

A heartbeat only verifies the authenticated registration and advertises
zero work capacity. It does not establish provider readiness.

## Exercise one bounded job and drain

Offer one synthetic JSON-output API job using the configured local
profile and exact operator-pinned driver and model. Set
STAGING_PROVIDER_KEY in the operator session from a secure reader;
do not save its value in an environment file. The -e option below
passes the already-set credential without putting it in command arguments.
Unset the credential locally when staging work has finished.

~~~
dc run --no-deps --rm -T -e STAGING_PROVIDER_KEY runner controller-json-once \
  --state /var/lib/runner/state --alias staging --profile staging-provider \
  --driver openai-compatible --model "$MODEL"
~~~

Check that the controller observed the exact leased attempt, renewed it
and acknowledged its receipt. Treat the JSON result as a candidate until
the controller validates it. Confirm there was one accepted receipt and
one actual provider call; these are not interchangeable. For a short
attended sequence, replace controller-json-once with
controller-json-loop and append --max-jobs 2 --idle-polls 2
--interval-seconds 10. Do not add an automatic restart policy.
SIGTERM/SIGINT stops further claims and permits bounded settlement of
current work. If the engine forces termination, reconcile the pending
attempt after restart; do not replay an uncertain call as new work.
The Compose service allows up to 3720 seconds to drain (one-hour job deadline plus settlement margin). An operator may lower the job and drain limits together.

An image rollback replaces code, not state or credential identity. Stop
and drain before replacing it. If a pending outbox or state format cannot
be safely read, keep the volume private and inspect it. Do not clear
receipts, delete the volume, or mint a second registration just to get a
green check.

## Native fallback and acceptance record

Without a container engine, the packaged binary can exercise the controller
protocol with loopback, temporary TLS and dummy credentials:

~~~
cargo build --release --locked --bin ap-runner
python3 deploy/check_native.py target/release/ap-runner --expect-no-policy
~~~

The native package workflow runs this **negative** smoke: it must get an
acknowledged managed-policy refusal for the exact lease and make zero API
requests. It does not provision a working NsJail or prove successful inference.
The independent systemd drain fixture covers the unit operation separately,
not a real inference under systemd.

For positive testing, use an already provisioned disposable NsJail profile as
the non-root Runner user. Bind the synthetic provider to an address reserved
for this isolated test that the jail is explicitly allowed to reach; do not
disable network isolation or expose the listener to public traffic:

~~~
python3 deploy/check_native.py target/release/ap-runner \
  --managed-profile TEST_PROFILE --provider-bind TEST_FIXTURE_IPV4
~~~

That smoke requires one synthetic API call, one correlated result and bounded
SIGTERM drain without another claim. It does not prove namespace boundaries,
live provider authentication, CLI support, or a full deployment. Record those
separately against the exact tested binary and jail policy.
