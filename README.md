# Runner

A reusable Rust runtime library and standalone CLI for executing AI agent workloads. The runtime uses a reviewed, repository-owned snapshot of [Laravel AI Rust](https://github.com/rivervo/laravel-ai), preserving its agent, provider, tool, middleware and usage semantics.

## Build

Use Git, rustup and a C toolchain on Linux. From the repository root, install the version in `rust-toolchain.toml`. The first build needs access to the pinned Git snapshot and Cargo dependencies.

```sh
rustup toolchain install 1.100.1 --profile minimal
cargo build --release --locked --bin ap-runner
cargo test --release --locked --lib
./target/release/ap-runner --help
sha256sum target/release/ap-runner
```

The release executable is `target/release/ap-runner`. Building leaves any running service unchanged. For a first installation follow [Managed Linux setup](#managed-linux-setup). For an existing installation drain active jobs before [upgrading](docs/native-release.md). Compare the installed binary digest with the reviewed build because multiple builds can report the same package version.

The `upstream` branch retains a repository-owned snapshot of Laravel AI Rust, including its original license. The runtime on `main` depends on an exact commit of that snapshot, not the moving branch or the original remote repository. This keeps existing builds independent of upstream repository changes or removal. The snapshot is updated only deliberately after review and compatibility testing; existing pinned commits must remain reachable. It is a backup mirror, not a second runtime development branch. Current snapshot `c207b9b8974e0e6bf4154cb8506ab591cab2fe95` preserves the source tree of original revision `2a72ddcfe35dafb71d748ac7cadb5b47ae9717b2` (Laravel AI Rust 0.4.0). Prefer contributing fixes to the original project rather than introducing untracked divergence in the mirror.

## Managed Linux setup

Install the reviewed Linux binary once, then prepare the host and its single
native systemd service:

```sh
sudo install -D -m 0755 target/release/ap-runner /usr/local/bin/ap-runner
sudo ap-runner setup
ar() { sudo -u ap-runner -- /usr/local/bin/ap-runner "$@"; }
ar register --alias controller-a --capacity 4
ar register --alias controller-b --capacity 2
sudo ap-runner start
ar status
ar doctor
```

Registration prompts for the controller URL and one-use token; use protected
stdin for automation, never a secret argument or environment variable.
Approve existing integrated profiles once with `ar configure --shared --profile coding`
(or specify `--driver` and `--model` for narrower policy). New registrations
inherit the shared allowlist; older registrations and restrictive aliases use
`ar configure --alias NAME --inherit-shared` explicitly. Discovery never grants
access, installs a vendor CLI, or authenticates.
Capacity is local to each alias, not borrowed from another. Status separates
claimed jobs, executing jobs, configured ceiling, effective ceiling and last
advertised capacity. See deployment guide for native account limitations.
The daemon reloads alias settings without a service per controller.
Use `configure`, `unregister`, `stop`, `restart`, and `logs` for operations.
To start after reboot, an administrator may explicitly enable
`ap-runner-native.service`. Setup itself neither starts nor enables the
service, registers a controller, logs into a vendor account, or opens job
Internet access.

See [native deployment](docs/deployment.md) for the full register, configure,
re-register and upgrade flow, [managed setup](docs/managed-setup.md) for
operator CLI authentication and sandbox readiness, and
[verified native release updates](docs/native-release.md) for the drain-first
binary updater. See [production operations and acceptance](docs/production-operations.md)
for JSON status, explicit provider checks, release compatibility and evidence collection.

## Native Codex configuration

Follow [managed setup](docs/managed-setup.md#connect-an-operator-installed-cli) for CLI installation, profile creation and authentication. The native adapter checks for `codex-cli 0.180.0`. Run Doctor under the service identity with the name of your configured profile.

```sh
runner_cli() { (cd / && sudo -u ap-runner -- /usr/local/bin/ap-runner "$@"); }
runner_cli doctor --mode cli_agent --profile coding --driver codex --online
runner_cli status
```

Online Doctor checks connectivity and local readiness. Verify execution with an authorized job before relying on a profile.

### Controller polling

For an existing alias, change only the polling interval with the following command.

```sh
runner_cli configure --alias controller-a --interval-seconds 1
```

The daemon reloads the alias configuration and preserves its provider list. Shorter intervals reduce pickup latency and increase idle requests. Valid values are 1 through 120 seconds. The default is 15 seconds.

### Structured responses

Codex native JSON jobs with schema title `runner-structured-response-v1` use structured output after sandbox preflight. The optional description `runner-low-effort-v1` requests low reasoning effort for short jobs. Artifact jobs retain the workspace protocol. If a job reports `invalid_workspace_result`, compare binary digests and check `journalctl -u ap-runner-native.service` for aggregate tool counts. Exit code zero alone cannot confirm a valid result file.

## Library integration

Add the runtime using an ordinary Cargo Git dependency pinned to a reviewed revision:

```toml
[dependencies]
ap-runner = { git = "https://github.com/toancong/ap-runner.git", rev = "<reviewed-commit>" }
```

Cargo resolves the library and its SDK dependencies during a normal build. No separate binary installation or Git checkout is required. Commit the consuming application's Cargo.lock and build with `--locked`.

The public library exposes `application()`, `run_cli()`, `execution::{Job, Provider, load_provider, execute}`, `ToolDefinition`, `NativeTool`, and the underlying `laravel_ai` crate. `execute` expects a validated job and an active Laravel application context configured for the worker provider. `run_cli()` is a synchronous entrypoint; call it before entering an existing asynchronous runtime. Consumers may spawn their own executable in a separate process to run worker commands. Keep provider credentials scoped to that process. Process isolation alone is not a security sandbox.

See `examples/validate_job.rs` for a typed job and tool schema validation example. The execution receipt preserves its JSON contract; `execution::ExecutionErrorCode` enumerates the known runtime failure codes.

For controller ledger reads, use `controller::Store::job_scope(alias)` to resolve the current local registration incarnation; existing legacy scope keys remain readable.

The standalone CLI is a thin entrypoint using the same library. Compatibility is tested against the pinned Laravel AI SDK; this does not imply that every upstream capability is exposed by the runner.

## Local execution

The daemon also preserves private filesystem-backed local job submission, bounded process-based workers, and API-provider inference. This trusted local compatibility path is not the remote sandbox boundary.

```sh
target/release/ap-runner configure-provider --state ./storage --name local --file provider.json
target/release/ap-runner daemon --state ./storage --capacity 4
```

Example provider configuration (set the named environment variable separately):

```json
{"driver":"openai-compatible","url":"http://localhost:1234/v1","key_env":"LOCAL_AI_KEY"}
```

Example job:

```json
{"provider":"local","model":"local-model","instructions":"Answer concisely.","input":"Hello"}
```

Submit and inspect from another terminal:

```sh
target/release/ap-runner submit --state ./storage --file job.json
target/release/ap-runner summary --state ./storage
target/release/ap-runner discover
```

Results are stored in the private state directory. Interrupted claims are not automatically replayed. The discover command reports executable presence, not authentication or availability.

## Controller integration

A trusted local controller can invoke the execute-job command with a private job and result file. Provider configuration is supplied through RUNNER_PROVIDER_CONFIG. Optional RUNNER_CONTROLLER_SOCKET points at a private Unix socket. Requests and responses use a four-byte big-endian length followed by UTF-8 JSON (maximum 16 MiB). Supported requests are before_step, after_step, tool and infer. The controller must reply with an object containing ok: true and result. A lost or invalid response fences subsequent execution; requests are never automatically replayed. The socket and job files must be owned by the trusted operator, not exposed to arbitrary users.

## Remote controller registration

An opt-in [Runner-owned v1 contract](contracts/v1/registration.md) defines
registration and credential rotation. Controller implementations must conform to the versioned protocol.

    ap-runner register --state ./storage --alias example --url https://controller.example/runner/v1/ < one-use-token
    ap-runner controller-refresh --state ./storage --alias example

Supply the one-use token via stdin, not an argument or environment variable.
Use private storage and remove the token input file after it is consumed.
Separate aliases keep independent controller sessions. The normal daemon loads registered aliases and their explicit local provider policies. Enrollment alone does not establish execution readiness. Old enrollment and refresh commands are compatibility/diagnostic interfaces; use `register` for normal operations.

### Disposable API probe

For controlled testing only, an opt-in controller implementing
[transport v1](contracts/v1/transport.md) can expose one text-only inference
probe:

    ap-runner controller-probe --state ./storage --alias example --profile fixture --driver openai-compatible --model fixture-model

The explicit local profile, driver and model must match the offer. The probe
uses no tools or artifacts, makes at most one provider step, and is bounded by
15 seconds plus the lease. It persists a terminal receipt before sending it.
A repeat after a broken delivery uses that saved receipt when the controller
still holds the claim; a persisted start with no receipt remains unknown.
The probe is not needed for normal daemon operation and does not verify
workspace execution, production providers, or an application workflow.

## Status

The local controller interface supports dynamic tool grants, native provider tools and external inference. Remote provider execution requires a local NsJail profile and uses the bounded v1 modes described below. The native service manages independent alias admission, sessions, and durable claims; older controllers may only support registration-only heartbeat and one outstanding lease. Remote tool-grant dispatch, lease-scoped provider credential resolution and binary artifact transport remain separate contract capabilities, not implied by this daemon. Do not use this release for untrusted workloads or expose the private state directory. The runtime has not yet been validated in a production deployment.

## Bounded structured inference

A controller may lease a JSON-output API job to an operator-pinned local
profile, driver and model. Use the one-shot command
`controller-json-once --state ./storage --alias example --profile fixture --driver openai-compatible --model fixture-model`.
It accepts one bounded API inference without tools or filesystem access and
returns a strict JSON object candidate. The offered schema guides inference;
the controller still owns authoritative schema and business validation.
The local outbox can resend the same receipt after transport interruption. Terminal HTTP 409/410 rejection preserves a private delivery disposition and the original durable receipt, but does not count as acknowledged; it permits a new independent claim. Size and monitor the private state filesystem; records are not implicitly evicted.
This one-shot command is a diagnostic rather than a production scheduling requirement.

For a short attended polling session, use the same profile options with
`controller-json-loop`. Set `--max-jobs`, `--idle-polls`, and
`--interval-seconds` to bound the session. The loop drains its current job on
SIGTERM or SIGINT before exiting rather than claiming more work. JSON jobs
require an authenticated lease renewal before starting and renew during work;
a fence stops the local execution and uncertain provider outcomes are never
replayed automatically. Use `daemon` for production. The older `--continuous` interface remains for compatibility, not as the installed native service entrypoint. The local operator can add exact profile/driver/model tuples with `--additional-profiles /path/to/allowlist.json` (a JSON array of objects with `profile`, `driver`, `model` strings); the existing three flags remain the primary tuple. The offer selects only a matching approved tuple, never a new profile or mode privilege. Long renewable JSON jobs honor `--max-timeout-seconds` (default 3600, limited by local policy and active lease).

See [Restricted CLI JSON inference pilot](docs/restricted-cli-inference.md) for operator-installed subscription CLIs.

See [Managed Linux setup](docs/managed-setup.md) for Linux bootstrap, local CLI integration and diagnostics. [Managed workspace agents](docs/managed-workspace-agent.md) describes native workspace execution and the optional gateway configuration. [Acceptance](docs/managed-acceptance.md) separates software, Linux runtime and live provider verification.

See [Managed remote provider boundary](docs/managed-provider-boundary.md) for API and CLI jail policy prerequisites. A missing jail never falls back to direct execution.
