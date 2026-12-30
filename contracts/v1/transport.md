# Runner v1: poll, lease renewal and terminal receipt

The Runner repository owns these envelopes. These endpoints are HTTPS JSON
POSTs relative to the controller's configured base ending in /runner/v1/.
Use the active access token in the Authorization: Bearer header on every request.
No automatic redirects, credential logging or changes of controller origin
are permitted. The trusted controller determines the app/workspace/tenant
scope bound to each registration; registration_id is a correlation field,
not an authentication claim.

## POST poll

Body: {"version":1,"registration_id":"test-registration-a"}.

A controller may advertise the optional `scoped_poll: true` in its heartbeat
acknowledgement. Only then may the runner send the optional nonempty
`profiles` array (up to 64 tuples):

```json
{"version":1,"registration_id":"test-registration-a","profiles":[{"profile":"coding","driver":"codex","model":"*"}]}
```

These tuples represent the local profile reservation and operator model policy.
The controller must atomically claim only an otherwise-authorized job whose
local_profile ref, driver and concrete model match one of the tuples. A quoted
`"*"` in the policy matches any permitted concrete model; a request may not
select the wildcard itself. Return null when no matching job can run; do not
claim another profile or a lease_reference. Distinct workers may poll for
different profiles concurrently under the same registration; keep per-registration
capacity, per-attempt uniqueness and lease fencing atomic. An absent profiles
field retains unfiltered v1 semantics. An ignored filter is a protocol violation;
the runner denies an out-of-scope offer and persists that denial across restart.
The filter is a restriction, never a grant or evidence of provider readiness.

Response: {"version":1,"claim":null}, or a claim containing the v1 job_offer,
an opaque lease_token, and lease_expires_at in Unix seconds. A missing claim
field is invalid: null explicitly says no authorized work was available.

A controller issues a claim only after an atomic reservation for this
registration. The lease binds the same registration, job key, attempt ID,
and the exact request digest. A lost poll response may return the same
still-active claim, but it must not cause a second provider invocation or
give the same attempt to a different registration. The Runner verifies
expiry, wire shape, and the exact request hash, validates the descriptor,
then records the offer durably before execution. Persisted offer identity
alone is not permission to invoke again after a crash. If an invoked attempt
is uncertain, fence it instead of assuming the provider was never called.

The initial claim starts at revision 0. Jobs and receipts remain bound to
the original execution identity and lease proof even when authority is renewed.

## POST renew

The request contains version, registration_id, the original lease_token,
job_key, attempt_id, request_sha256, and the last accepted revision. Retries
of the same unresolved request present the same revision and proof.
Authenticate the active registration before looking up the lease. Check
the original correlation fields and bound registration, not just a token
or a revision number.

The response is a v1 job_control containing the same job key, attempt and
request digest. Its revision is exactly the presented revision plus one.
A successful continue carries lease_expires_at in Unix seconds, strictly
later than the runner's current time when accepted. A cancel or fence
carries no expiry; an explicit null is invalid too. Apply responses only
to the outstanding request. Neither a stale nor a skipped revision
authorizes continuing work.

The controller commits each renewal outcome once. If a response is lost,
the exact still-authorized retry returns the already committed control
message; it does not grant a longer expiry or advance a second revision.
A changed correlation or token is not a retry. A cancelled, fenced, or
expired execution cannot be made active again by a delayed renewal or
result. Do not assume an expired worker never reached its provider.

The runner stops when cancellation, fencing, or expiry is observed. A
transient renewal failure does not extend the last accepted lease.
An implementation that does not renew must stay within its single
granted lease. Authentication, restart fencing and stopping execution
are implementation responsibilities outside the DTO.

## POST receipt

Body: version, registration_id, lease_token for the claimed attempt, and a
v1 job_receipt with its exact correlation and stable receipt ID.

The controller checks active Bearer authentication and verifies that the
lease proof belongs to the registration and exact attempt. An identical
receipt already committed for that exact lease is acknowledged again even
after lease expiry, with no second application update or usage entry.
Different payloads, credentials or attempt identities are rejected; an
expired uncommitted receipt is non-retryable and must not promote outputs.
Receipt application and replay identity must become durable in the same
transaction before sending {"version":1,"accepted":true}. A negative or
malformed acknowledgment is not success.

The lease proof is sensitive and never becomes part of provider settings,
prompts, output artifacts, ordinary logs or telemetry. A durable private
outbox (if implemented) must apply the same credential handling as session
state. The Runner must not use an app's controller or lease identity to
obtain authority in another app.

## Fixtures and scope

transport.schema.json references the bundled execution.schema.json. Resolve
the sibling in an offline schema registry at the matching synthetic
schema URI; the reserved .invalid host is not a network endpoint.
transport-fixtures.json has synthetic positive and negative JSON bodies
which can be validated in any client language. lease-fixtures.json also
contains correlated lease-renewal vectors. Their invalid examples include
well-shaped controls with a wrong identity or unexpected revision. Those
require the exact offer, previous revision, current time and registration
context to detect. The wire-size limits and expiry checks also go beyond
schema shape. Schema
success does not authorize execution, prove a lease exists, validate an
LLM result, or implement receipt deduplication.

## Optional artifact transport (v1 additive extension)

Only when an offer declares input artifacts or artifact output and the local
execution policy supports it, the runner calls two fixed endpoints relative to
the registered origin. The controller MUST check the live registration bearer
AND active lease against the exact job, attempt, digest, artifact direction,
logical path and checksum. It must reject fenced, cancelled, expired or
cross-registration transfers. No arbitrary upload/download URL is accepted.

Both endpoints use the sensitive X-Runner-Lease header and these correlation
headers: X-Runner-Version (1), X-Runner-Registration, X-Runner-Job,
X-Runner-Attempt, X-Runner-Request-Sha256. They also use the registration
Authorization bearer. Neither the lease nor bearer crosses the managed jail.

- POST artifact/download: JSON input manifest {path,sha256,bytes,content_type?}.
  Response 200 streams the exact binary, with matching Content-Type if
  declared and Content-Length when known. The Runner bounds bytes, verifies
  SHA-256, and promotes a verified temporary file into the private input tree.
- PUT artifact/upload: streamed binary body, Content-Length, Content-Type,
  X-Runner-Artifact-Sha256; X-Runner-Artifact-Path contains the logical UTF-8
  path encoded with application/x-www-form-urlencoded escaping (decode once,
  then validate). Response is exactly
  {"version":1,"accepted":true,"path":"out.bin","sha256":"<digest>","bytes":123}.
  An accepted upload stages data for that exact lease and must not itself
  promote an application result. Controller commits identical content
  idempotently by lease/attempt/path/digest and denies conflicting data.
  Only a verified current terminal receipt promotes artifacts; rejected,
  unknown or fenced attempts leave staged data unpromoted.

Transfers retry bounded transport interruptions using the same identity; no
provider invocation is retried. HTTP client errors are not retried. Files are
streamed, never base64-encoded. Defaults: per-direction total bytes 512 MiB,
per-transfer request timeout 120 seconds; operator overrides
RUNNER_ARTIFACT_MAX_BYTES (1..16 GiB) and RUNNER_ARTIFACT_TRANSFER_SECONDS
(1..1800). The existing attempt deadline and lease supervision also apply.

Native workspace jobs use /workspace/input and /workspace/output. Only
declared output paths are collected after the managed process stops, with
no-follow component resolution and regular single-link file checks.
Controller-side content validation and retention remain authoritative.
Legacy text and JSON jobs do not call these endpoints.

## Optional remote tool dispatch (managed API jobs)

A renewable API inference offer may include nonempty tool_grant_refs and a
bounded max_steps (1–100). No tool descriptors or arbitrary endpoints are
trusted from the offer. Before invoking the provider, POST tools/catalog with
the usual lease correlation (version, registration_id, lease_token, job_key,
attempt_id, request_sha256) and payload {"grant_refs":[...]}. Return
{"version":1,"definitions":[{"grant_ref":"...","definition":{"name":"...",
"description":"...","schema":{"type":"object",...}}}]}. The returned references
must match the offered set, names must be unique, and schemas must be supported
by the existing harness. A revoked/missing grant stops the attempt.

The managed API worker connects through a per-attempt Unix socket mounted
read-only. The host runner forwards before_step, after_step and tool messages
to POST tools/dispatch with the identical lease correlation. The payload is
{"method":"tool","grant_ref":"...","params":{"name":"...","call_id":"...",
"arguments":{...}}} for tool calls; step notifications lack grant_ref.
The controller must revalidate the active lease, grant and affected action
before dispatch, and ensure call identity idempotency. The runner rejects
ungranted names and never replays an observed call ID. Return
{"version":1,"result":{...}}. For a tool, result {"text":"..."} conveys the
result, or {"outcome":"approval_required","approval_ref":"..."} means a real
pause before the side effect. The runner fences further calls and emits the
existing approval_required receipt. Malformed or missing responses are
uncertain outcomes, not permission to retry the tool.

## Optional lease-scoped API credential

For an API inference lease_reference, the controller may specify
provider.resolution.profile to select a particular operator-approved local
profile, independently of the opaque credential reference. If absent, the
profile/driver/model policy must select exactly one eligible API profile; no
ambiguous fallback. Scoped polling must match that profile and model within
the reserved tuple. A lease-only profile explicitly sets
allow_lease_credentials: true and has no key or key_env. The local profile
pins endpoint, driver and options; the controller cannot set those.

POST credential/resolve uses the same active lease correlation and payload
{credential_ref,profile,driver,model}. The response is exactly
{version:1,credential_ref,key,expires_at} with the same reference and an expiry
covering the bounded attempt. A short/invalid/revoked resolution fails without
calling the provider. The secret is passed in memory and through the existing
private stdin provider pipe; it never enters the workspace or ledger. Native
subscription credentials cannot be resolved or exported this way.

## Native CLI remote tools and extended results

Native workspace mode with offered tool_grant_refs also uses the catalog
and dispatch endpoints. The existing vendor agent harness runs its own
tools. A fixed local stdio MCP server in the managed process forwards
only those remote calls to the private parent socket. It has no controller
address, bearer, lease proof, credential-home access requirement, arbitrary
server command or tool execution of its own. The native provider is
configured for only the generated server; built-in local tool restrictions,
native credential isolation and outer NsJail remain in force. The controller
revalidates authorization before execution. Approval response stops the
supervised provider and returns the exact approval receipt, never a fake
completed result. A silently skipped MCP server is not execution readiness.

A Runner may opt in to bounded native read overlap by supplying
`X-Runner-Parallel-Read-Only: 1` on the existing tools/catalog request.
This is compatibility negotiation only, not an authorization claim. A
controller that supports it may return `parallel_read_only: true` alongside
an individual granted definition for a native CLI attempt, only if the
controller independently establishes that the grant is safe to execute
concurrently, performs no mutation and cannot publish dynamic input
artifacts. Absence (including older controllers) means false. Older Runners
do not send the header and must receive the unchanged strict catalog shape.
The Runner publishes MCP readOnlyHint only from these authoritative flags;
model/agent-supplied hints cannot expand eligibility.

For each native attempt at most two independently admitted eligible read
calls may overlap. All other calls use exclusive admission, including
unknown/unproved tools, mutating tools and any dynamic artifact retrieval;
dependent calls still await their prerequisites in the native harness.
Every request retains its original call ID, lease correlation, current
controller authorization and individual result. Approval or an uncertain
response stops further admission; admitted reads are drained before
returning an authoritative approval pause. Cancellation/fencing drops the
attempt, and unresolved dispatched calls must never yield a successful
terminal receipt. Unexpected dynamic-input artifacts from a parallel read
are rejected before any file staging or publication. The managed API
inference SDK path remains sequential.

Renewable API, restricted CLI and native workspace jobs can return bounded
text. The CLI continues to use its JSON result mechanism with one text field;
the Runner unwraps it for a text receipt. The legacy short registration
probe remains on its previous contract. An explicit receipt_details=true
or use of new transfer/tool/lease-reference features enables the optional
exit_code field when a process exit code was actually observed; otherwise
legacy strict receipt shapes are preserved. Attempt duration is measured
locally; no duration is reconstructed after a crash. The pinned SDK can
identify some provider failures but does not preserve all status/reset
details. Unobserved metadata is omitted; interrupted effects are uncertain.

The native stdio bridge derives a call identity from the RPC ID, not the tool
arguments: a changed payload under the same ID is still a replay, and the
trusted parent rejects it. Initial readiness probe and actual tool-catalog
discovery are distinct. The controller remains responsible for live grant
revocation and idempotency across Runner restarts.

A terminal receipt retains observed usage/exit/model metadata even when
validation or artifact delivery fails. A fenced/expired or cancelled attempt
with possible effects is still `unknown`; distinct error codes identify
timeout, expiry or authoritative stop without declaring execution retry-safe.
Only provider evidence may supply reset and HTTP details, and transport
rejection codes identify controller/transfer status rather than a model HTTP
response. The existing receipt-details opt-in governs optional exit_code
for old strict clients. No worker or controller may promote a required artifact
until the exact transfer and correlated current-attempt receipt are accepted.

### Attachment inputs for restricted inference

Renewable `api_inference` and `cli_inference` offers can use the same
`input_artifacts` manifest and lease-scoped download as `cli_agent`.
Controllers should require authenticated heartbeat runner_version >= 0.1.1 for inference offers with nonempty input manifests. Older binaries reject these offers before execution; avoid claiming work they cannot execute. The heartbeat and protocol remain v1. No workspace grant is required for inference. The input directory is private,
read-only in the jail, and removed with the attempt. It is separate from
the API job descriptor and the output directory. The original declared MIME,
length and SHA-256 are checked before use. Inference has additional local
bounds (32 MiB combined file bytes, 1 MiB UTF-8 text). Text is projected as
untrusted quoted content; binary data never becomes text prompt material.
No mode substitution occurs.

Native API input uses the pinned SDK's image and document content parts.
PDF input request serialization is implemented by the SDK OpenAI, Azure, Anthropic, Gemini, xAI, Bedrock, Mistral and OpenRouter gateways; image input request serialization also exists for Groq, DeepSeek, Ollama, Cohere and OpenAI-compatible drivers. This is transport support, not a declaration that every model or
compatible endpoint understands those parts. Controllers still need to select
a compatible model. Text input uses a UTF-8 reading path for all supported API
drivers. Unsupported types or malformed files report a validation error
(`unsupported_attachment`, `invalid_attachment_content`).

Codex restricted inference uses the native app-server `localImage` input,
not a file-reading tool invocation. Its protocol does not expose a native
PDF document input; a PDF request fails closed in this mode. Claude restricted
inference uses print-mode stream-json, with native image/document user content
blocks and no tools. AGY remains unavailable for restricted tool-free inference
because its supported headless contract cannot disable every tool. Native
workspace agents continue using their authorized native harness and read-only
input paths; the controller must authorize that mode explicitly. No upload or
tool authority is implied by an input file.

References:
- [Codex 0.179 native input schema](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/app-server-protocol/schema/json/v2/TurnStartParams.json#L659-L689), [0.180 native input schema](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/app-server-protocol/schema/json/v2/TurnStartParams.json#L679-L709)
- [Claude Code CLI reference](https://code.claude.com/docs/en/cli-reference)
- [Claude streaming structured user input](https://code.claude.com/docs/en/agent-sdk/streaming-vs-single-mode)
- [Claude native image content](https://platform.claude.com/docs/en/build-with-claude/vision)
- [Pinned SDK native attachment serialization tests](https://github.com/toancong/ap-runner/blob/c207b9b8974e0e6bf4154cb8506ab591cab2fe95/tests/attachments.rs)

Automated fixtures exercise actual native subprocess input and SDK HTTP
serialization. Live vendor/model comprehension and Linux runtime acceptance
remain separate operator checks.

### Tool-authorized retrieved inputs

Controllers can return an additive `input_artifacts` field on the successful
result of an already granted tool dispatch:

```json
{"version":1,"result":{"text":"Retrieved verified input",
 "input_artifacts":[{"path":"history/opaque-version/image.png",
 "sha256":"<64 lowercase SHA-256 hex characters>","bytes":123,
 "content_type":"image/png"}]}}
```

Use this extension only with authenticated heartbeat `runner_version` >= 0.1.2
and a tool-capable execution mode. The controller must independently authorize
the exact revision, grant, registration, live lease, attempt and request digest
at each tool call and subsequent artifact download. A rejected, fenced or
approval-pending tool result cannot carry additional inputs. This extension
does not grant file access to the runner by path or URL.

The parent uses the same lease-bound `artifact/download` endpoint with the
exact returned manifest. New files stay in an unmounted private staging directory
until validated; only verified inputs are published to the attempt-specific
read-only `/workspace/retrieved/<manifest.path>`. Up to ten distinct images or
PDFs and twenty MiB total are allowed for retrieved inputs per attempt, also
bounded by remaining initial-plus-retrieved input byte quota (32 MiB for API
inference and the configured workspace byte limit for native workspace work).
These limits do not reduce the pre-existing initial-only artifact policy.
A later granted tool call must
authorize the same immutable identity again before cached bytes may be used;
existing delivered data cannot be retroactively removed from the model's memory.
The controller should terminate or fence ongoing execution when grants or source
authorization are revoked. Scratch and cached bytes are scoped to the attempt,
not retained across retries.

Native workspace agents receive a verified local path via the existing MCP tool
response and use their own authorized native file tools. The runner does not
add a harness, PDF extraction engine or new provider invocation. Native reading
capability still depends on the vendor and configured sandbox tools.

For API inference with granted tools, the worker's pinned SDK `Tool::handle`
returns text only. The existing public `PendingStep.messages` middleware seam
allows injecting `Message::user_with` with SDK-typed Image/Document content
parts into the **immediately following** native request, after the matching
successful tool result. The runner consumes those pending descriptors once; no
binary data is put in tool text, controller dispatch receipts, persisted
conversation history, or replayed on unrelated later inference steps. A fresh
read is required to obtain the media again. Restricted CLI inference has no
tools and continues to accept only explicit current native attachments.

Source evidence: [pinned SDK middleware](https://github.com/toancong/ap-runner/blob/c207b9b8974e0e6bf4154cb8506ab591cab2fe95/src/middleware.rs),
[pinned SDK agent loop](https://github.com/toancong/ap-runner/blob/c207b9b8974e0e6bf4154cb8506ab591cab2fe95/src/agent.rs)
and [native typed user message](https://github.com/toancong/ap-runner/blob/c207b9b8974e0e6bf4154cb8506ab591cab2fe95/src/messages.rs).
