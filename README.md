# Runner

A reusable Rust runtime library and standalone CLI for executing AI agent workloads. The runtime uses [Laravel AI Rust](https://github.com/rivervo/laravel-ai) directly, preserving its agent, provider, tool, middleware and usage semantics.

## Build

Install a Rust toolchain supported by the SDK (Rust 1.99 or later).

```sh
cargo build --release
```

The original Laravel AI SDK revision is pinned in `Cargo.toml`. The historical `upstream` snapshot is retained for old revisions only; new builds depend directly on the original SDK. Changes to the SDK should be contributed to its upstream project rather than duplicated here.

## Library integration

Add the runtime using an ordinary Cargo Git dependency pinned to a reviewed revision:

```toml
[dependencies]
ap-runner = { git = "https://github.com/toancong/ap-runner.git", rev = "<reviewed-commit>" }
```

Cargo resolves the library and its SDK dependencies during a normal build. No separate binary installation or Git checkout is required. Commit the consuming application's Cargo.lock and build with `--locked`.

The public library exposes `application()`, `run_cli()`, `execution::{Job, Provider, load_provider, execute}`, `ToolDefinition`, `NativeTool`, and the underlying `laravel_ai` crate. `execute` expects a validated job and an active Laravel application context configured for the worker provider. `run_cli()` is a synchronous entrypoint; call it before entering an existing asynchronous runtime. Consumers may spawn their own executable in a separate process to run worker commands. Keep provider credentials scoped to that process. Process isolation alone is not a security sandbox.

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

## Status

The local controller interface supports dynamic tool grants, native provider tools and external inference. A remote controller, authenticated transport, CLI-specific adapters, workspace isolation, sandboxing and durable external tool receipts must be supplied separately. Do not use this release for untrusted workloads or expose the private state directory. The runtime has not yet been validated in a production deployment.
