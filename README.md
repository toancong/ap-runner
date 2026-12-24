# Runner

A reusable Rust runtime library and standalone CLI for executing AI agent workloads. The runtime uses a reviewed, repository-owned snapshot of [Laravel AI Rust](https://github.com/rivervo/laravel-ai), preserving its agent, provider, tool, middleware and usage semantics.

## Build

Install the pinned stable Rust toolchain (1.100.1); the committed Cargo.lock records the tested dependency resolution.

```sh
cargo build --release --locked
```

The `upstream` branch retains a repository-owned snapshot of Laravel AI Rust, including its original license. The runtime on `main` depends on an exact commit of that snapshot, not the moving branch or the original remote repository. This keeps existing builds independent of upstream repository changes or removal. The snapshot is updated only deliberately after review and compatibility testing; existing pinned commits must remain reachable. It is a backup mirror, not a second runtime development branch. Current snapshot `c207b9b8974e0e6bf4154cb8506ab591cab2fe95` preserves the source tree of original revision `2a72ddcfe35dafb71d748ac7cadb5b47ae9717b2` (Laravel AI Rust 0.4.0). Prefer contributing fixes to the original project rather than introducing untracked divergence in the mirror.

## Managed Linux setup

See [managed setup and acceptance](docs/managed-setup.md) for the host setup
helper, operator CLI lifecycle, and the credential-free `doctor` check.
Setup does not enable a remote mode, log in to an account, or grant Internet
access. Those require separate operator-controlled settings and acceptance.

## Library integration

Add the runtime using an ordinary Cargo Git dependency pinned to a reviewed revision:

```toml
[dependencies]
ap-runner = { git = "https://github.com/toancong/ap-runner.git", rev = "<reviewed-commit>" }
```

Cargo resolves the library and its SDK dependencies during a normal build. No separate binary installation or Git checkout is required. Commit the consuming application's Cargo.lock and build with `--locked`.

The public library exposes `application()`, `run_cli()`, `execution::{Job, Provider, load_provider, execute}`, `ToolDefinition`, `NativeTool`, and the underlying `laravel_ai` crate. `execute` expects a validated job and an active Laravel application context configured for the worker provider. `run_cli()` is a synchronous entrypoint; call it before entering an existing asynchronous runtime. Consumers may spawn their own executable in a separate process to run worker commands. Keep provider credentials scoped to that process. Process isolation alone is not a security sandbox.

See `examples/validate_job.rs` for a typed job and tool schema validation example. The execution receipt preserves its JSON contract; `execution::ExecutionErrorCode` enumerates the known runtime failure codes.

The standalone CLI is a thin entrypoint using the same library. Compatibility is tested against the pinned Laravel AI SDK; this does not imply that every upstream capability is exposed by the runner.

## Local execution

The current implementation supports private filesystem-backed job submission, bounded process-based workers, and API-provider inference.

```sh
target/release/ap-runner register --state ./storage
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

    ap-runner controller-enroll --state ./storage --alias example --url https://controller.example/runner/v1/ < one-use-token
    ap-runner controller-refresh --state ./storage --alias example

Supply the one-use token via stdin, not an argument or environment variable.
Use private storage and remove the token input file after it is consumed.
Separate aliases keep independent controller sessions. The daemon still runs
local jobs only; registration does not enable remote execution.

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
The ordinary daemon still does not consume remote jobs. This probe does not
verify workspace execution, production providers, or an application workflow.

## Status

The local controller interface supports dynamic tool grants, native provider tools and external inference. Remote provider execution requires a local NsJail profile and uses the bounded v1 modes described below. The native polling service supports one registration and one leased attempt at a time; remote tool-grant dispatch, lease-scoped credentials and binary artifact transport are not implemented. Do not use this release for untrusted workloads or expose the private state directory. The runtime has not yet been validated in a production deployment.

## Bounded structured inference

A controller may lease a JSON-output API job to an operator-pinned local
profile, driver and model. Use the one-shot command
`controller-json-once --state ./storage --alias example --profile fixture --driver openai-compatible --model fixture-model`.
It accepts one bounded API inference without tools or filesystem access and
returns a strict JSON object candidate. The offered schema guides inference;
the controller still owns authoritative schema and business validation.
The local outbox can resend the same receipt after transport interruption. Terminal HTTP 409/410 rejection preserves a private delivery disposition and the original durable receipt, but does not count as acknowledged; it permits a new independent claim. Size and monitor the private state filesystem; records are not implicitly evicted.
This command does not enable daemon scheduling.

For a short attended polling session, use the same profile options with
`controller-json-loop`. Set `--max-jobs`, `--idle-polls`, and
`--interval-seconds` to bound the session. The loop drains its current job on
SIGTERM or SIGINT before exiting rather than claiming more work. JSON jobs
require an authenticated lease renewal before starting and renew during work;
a fence stops the local execution and uncertain provider outcomes are never
replayed automatically. Use `--continuous` instead of job and idle caps for a service-managed polling loop; it keeps the same single-job admission, deadline, outbox and graceful drain. This remains one registration and one job at a time. The local operator can add exact profile/driver/model tuples with `--additional-profiles /path/to/allowlist.json` (a JSON array of objects with `profile`, `driver`, `model` strings); the existing three flags remain the primary tuple. The offer selects only a matching approved tuple, never a new profile or mode privilege. Long renewable JSON jobs honor `--max-timeout-seconds` (default 3600, limited by local policy and active lease).

See [Restricted CLI JSON inference pilot](docs/restricted-cli-inference.md) for operator-installed subscription CLIs.

See [Managed Linux setup](docs/managed-setup.md) for Linux bootstrap, local CLI integration and diagnostics. [Managed workspace agents](docs/managed-workspace-agent.md) describes native workspace execution and the optional gateway configuration. [Acceptance](docs/managed-acceptance.md) separates software, Linux runtime and live provider verification.

See [Managed remote provider boundary](docs/managed-provider-boundary.md) for API and CLI jail policy prerequisites. A missing jail never falls back to direct execution.
