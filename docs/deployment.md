# Isolated staging: one bounded API Runner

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
