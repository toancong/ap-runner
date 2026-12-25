# Remote execution capability and acceptance

## Implementation boundaries

| Capability | Runtime path | Verification |
|---|---|---|
| API text/JSON | Managed worker, profile pinned; optional renewable tools | Existing SDK + controller fixtures; live provider pending |
| CLI inference | Restricted native provider contract, JSON or bounded wrapped text | Codex/Claude adapters; AGY remains fail-closed for restricted inference (no documented all-tools-disable boundary) |
| Native workspace | Fresh read-write scratch, native Codex/Claude/AGY harness inside managed jail | Operator-configured compatible profiles; real nested sandbox/provider acceptance separately |
| Binary artifacts | Native workspace input/output manifests, stream same controller origin | Actual loopback binary transfer, checksum, interruption, denial, declared paths; real controller pending |
| Remote tools | API SDK loop or native STDIO MCP, exact grant catalog and live dispatch | Unix framing, HTTP scoped transport, duplicate denial, approval pause; actual mounted socket/provider pending |
| Credential resolution | Local profiles; explicit lease-only API profile | Pinned endpoint, exact ref and expiry, rejected overrides, private stdin; actual controller/provider pending |
| Cancellation/fencing | Existing lease supervisor; broker, worker, transfers dropped | Lease/daemon regression; host process recovery acceptance separately |
| Error metadata | Typed SDK categories, observed process exit and attempt elapsed | Deterministic tests; unknown provider/reset metadata omitted |

Native CLI MCP launches a single fixed `/runner-bin mcp-stdio` server inside
the existing managed runtime. Codex 0.180.0 generated config was checked
against its [pinned config schema](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/core/config.schema.json).
Claude requires the approved direct restricted profile: safe mode would
disable MCP, so the job uses explicit strict server configuration plus
restricted mode, exact server command allowlist, disabled cloud connectors,
artifacts, hooks, plugin/skill sync and remote control. See
[CLI flags](https://code.claude.com/docs/en/cli-reference) and
[settings precedence](https://code.claude.com/docs/en/settings).
AGY uses only the generated, read-only workspace MCP config and the exact
server allow rule; the native account preflight still rejects custom MCP
and plugins. See [MCP configuration](https://antigravity.google/docs/mcp/?tab=cli)
and [permission syntax](https://antigravity.google/docs/permissions/?tab=cli).
No vendor account token is exported. The fixed tool broker is not a new
agent harness and provides no additional filesystem or shell privileges.

Media and binary processing belongs in native workspace jobs. Text inference
does not pretend to read or create arbitrary binary blobs; it can use a
controller-authorized tool to access controller-owned artifacts. A read-only
host repository binding is not implemented: the runner accepts only the
explicit isolated read-write scratch mode and refuses a broader unsupported
workspace request. Provider-only credentials never enter artifact files.

## Automated verification

`cargo test --locked` (no live charges); Python wire fixtures and deployment
unit tests. Local socket-pair framed transport and loopback HTTP exercise
actual scoped data transfer; they do not prove native provider compatibility.
A development environment without filesystem UDS bind or NsJail cannot prove
the actual mounted bridge. That is an explicit acceptance gate, not a
reason to pretend fixtures are a live run.

## Real acceptance, explicit opt-in (dedicated staging operator only)

Use approved local profiles, a fresh dedicated controller enrollment and
fresh job keys, not existing production work. Start each observer before
the daemon can claim the job. The controller must expose the new endpoints
in the transport contract and record authoritative tool and artifact events.
Never put real credentials in the test logs or controller prompts.

1. Native/managed setup and provider Doctor, no paid inference by default.
2. Prepare renewable API tool job whose remote tool returns a fresh nonce
   that is absent from all model input; expected JSON is `{"proof":nonce}`.
   Set RUNNER_ACCEPTANCE_TOOL_ALIAS, TOOL_JOB, TOOL_DRIVER, TOOL_PROOF
   (each prefixed RUNNER_ACCEPTANCE_) and run
   `cargo test --locked --test real_provider_acceptance live_remote_api_tool -- --ignored --exact`.
3. Repeat through each approved native CLI profile with
   `live_native_cli_mcp` and a distinct fresh nonce. Record actual authorized
   calls and exact receipt accepted in controller ledger. An invocation merely
   connecting the MCP server is not tool execution.
4. Configure a tool requiring approval; run `live_remote_tool_approval_pause`
   with the same alias/job env plus RUNNER_ACCEPTANCE_APPROVAL_REF. Inspect
   controller ledger to prove the affected action did not execute.
5. Stage known binary input, queue native workspace artifact job, verify
   both bytes and checksum delivered by controller. Set
   RUNNER_ACCEPTANCE_ARTIFACT_ALIAS, ARTIFACT_JOB, ARTIFACT_PATH and
   ARTIFACT_FILE (same prefix) and run `live_remote_artifact_receipt`. Provide
   a new file path for the actual exported/downloaded artifact; do not point
   at the original input. Controller must verify and promote only the
   accepted current attempt, and complete its own business validation.
6. Record exact runner/consumer SHA, alias/registration, attempt/job key,
   provider/version/model, accepted receipt, actual tool/artifact evidence,
   and result. Only then run multi-controller overlap observation on the
   approved pair; compare execution timing, not merely claimed job counts.

Live tests and controller-specific adapters are separate deployment gates.
No production-wide readiness claim follows from CI or fixtures.

The hosted Rust workflow also executes the filesystem-UDS SDK fixture
explicitly (ordinary local test lists it as ignored when the environment
cannot bind such sockets). This exercises the actual local SDK HTTP gateway,
tool result turn and approval stop with synthetic controller/provider peers,
not a live subscription or managed jail claim.

## Final execution review

Terminal result collection uses the vendor's native protocol, not a new
tool loop. For Codex native workspace execution, `exec --json` is read as
bounded individual events, retaining only terminal usage and outcome; large
legitimate command traces are no longer stored as one in-memory response.
AGY headless likewise streams events and checks effective model/workspace/
permission mode. The native vendor's own sandbox, tool selection, installation,
and login remain in force. Claude keeps its observed terminal JSON even if
the CLI exits nonzero, and uses the per-model usage map when present. A
missing, contradictory or failed terminal result cannot promote result.json.

Provider-specific limitations are deliberate:
- The pinned Codex exec JSONL terminal failure contains only a human message,
  not a typed HTTP/reset field. The restricted app-server adapter instead
  consumes its typed TurnError and HTTP detail where actually present.
- Claude restricted direct profiles with explicitly supplied MCP can be
  supported without enabling arbitrary connectors or hooks. Restricted
  mode with the selected file/shell tools and native network controls is a
  security boundary; older/gateway profiles lacking verified credential
  isolation for MCP remain unavailable rather than disabling that boundary.
- AGY vendor headless mode does not document a reliable all-tools-disable
  contract, and its sandbox flag is ineffective on an unavailable sandbox.
  Keep native workspace execution with real inner sandbox acceptance, and
  decline restricted tool-free inference. Its terminal token counters are
  retained as reported; no uncached count or reset is inferred from step
  accounting or human-readable errors.
- Artifact staging in the isolated job workspace is supported. Arbitrary
  external host workspace bindings, even read-only, are not required and
  remain unimplemented rather than broadening host access.

Official protocol references:
- [Codex 0.180.0 exec events](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/exec/src/exec_events.rs)
- [Codex 0.180.0 app-server turn schema](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/app-server-protocol/schema/json/v2/TurnCompletedNotification.json)
- [Claude CLI reference](https://code.claude.com/docs/en/cli-reference)
- [Claude Agent SDK token accounting](https://code.claude.com/docs/en/agent-sdk/cost-tracking)
- [AGY headless contract](https://antigravity.google/docs/cli/headless/)
- [AGY CLI reference](https://antigravity.google/docs/cli/reference/)

Receipt classification retains observed model/usage/exit status even when
output validation or artifact delivery fails. Typed provider errors retain
the available HTTP status, specific quota/spend reason and known model step.
A generic 404 is not proof of a missing model, a 429 is not automatically a
quota exhaustion, and missing counters or reset times are omitted. The pinned
SDK drops some upstream status/reset metadata on typed errors; no values are
invented. A transport rejection is identified separately from provider HTTP
failure. Whole-attempt timeout and lease expiry have distinct diagnostic
codes but unknown effects remain unknown. An authoritative pre-start cancel
or fence is persisted before clearing the outbox so its stale re-offer cannot
start a job. Running cancellation retains conservative unknown-outcome
evidence, never a claim that external side effects were undone.

Native MCP initializes only after a local catalog probe, but that probe does
not by itself prove the CLI discovered the catalog. Completion with offered
grants requires the actual list or a scoped tool dispatch. The same RPC ID
maps to one call ID even if arguments are changed, so the parent rejects
replay and revalidates authorization through the controller before a new
action. A repeated ID after a native server reconnect fails closed; it is not
a new logical grant.

Automated checks add real local process fixtures for a native stream larger
than the previous aggregate cap and for nonzero CLI terminal JSON; real
socket pair tests cover initialization versus discovery, revoked dispatch and
duplicate ID; real loopback HTTP checks corrupt downloads and rejected stale
uploads; a controller fixture verifies pre-start cancellation across restart
and duplicate offer. These verify transport and runtime code, not actual
subscription/provider credentials or a live controller.
