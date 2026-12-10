# Runner

A standalone Rust runtime for executing AI agent workloads. The runtime uses Laravel AI Rust from the maintained SDK snapshot in this repository.

## Build

Install a Rust toolchain supported by the SDK (Rust 1.99 or later).

```sh
cargo build --release
```

The SDK revision is pinned in Cargo.toml. The SDK source and its original license are available in the upstream branch.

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
