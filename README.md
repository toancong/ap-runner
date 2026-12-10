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

## Status

Remote controller integration, authenticated transport, CLI inference, tool execution, workspace isolation, sandboxing and durable tool receipts are not implemented yet. Do not use this release for untrusted workloads or expose the private state directory. The runtime has not yet been validated in a production deployment.
