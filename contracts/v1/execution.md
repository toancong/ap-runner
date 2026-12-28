# Runner v1 execution wire messages

This specification belongs to the Runner. Independent controllers can have
different models and policies; they adapt to this common interface. These shapes describe execution envelopes; they do not by
themselves implement transport, sandboxing, authentication, or execution.

## Controller connection

Configure a controller deployment base URL ending in /runner/v1/. Continue
using the base path when appending endpoints. Use one connection registration
per controller and authorization scope, with durable identity independent of
other registrations on the same daemon. Enrollment credentials and session
and lease credentials use the appropriate authenticated exchange and header
fields, not fields in these execution messages. The authenticated controller
and its registration determine the namespace; never infer tenant, workspace
membership, or provider rights from the strings in an envelope.

Only version 1 is defined here. Reject unrecognized message types, versions,
execution modes, or privileges rather than silently choosing a fallback.

## Offer and exact request identity

An offer contains job_key, attempt_id, request_sha256, and request_json. The
first two are opaque string IDs, scoped to the authenticated registration and
never interpreted as paths. A job key identifies **one submitted attempt**.
The controller must save the key, the attempt ID, and exact request bytes
before dispatch. Re-delivery uses the same three values. A deliberate new
attempt has a new key and a new attempt ID; app-level lineage between attempts
stays with the controller.

request_json is a JSON **string** at the envelope layer. Hash the UTF-8 bytes of
its unescaped string value, without a BOM, as lowercase SHA-256. Do not parse
and reserialize it before digest verification. Parse the verified value as
one JSON object and validate it against #/$defs/request independently;
JSON Schema contentSchema alone is not sufficient. Reject duplicate JSON
object keys in both the outer and inner parse and non-JSON numbers. A
different digest or attempt ID for an existing key is a conflict, not an
update. Concurrent re-delivery must converge on one durable job or receipt
before reporting success to the controller.

An offer is **not** a claim. Require current authenticated lease and rights
before starting execution. Application policies may withhold a lease or deny
specific tools/context even when the job descriptor is structurally valid.

## Modes, grants, output

| Mode | Behavior |
| --- | --- |
| api_inference | Model inference using a Runner-local profile or an opaque lease-scoped credential reference. |
| cli_inference | Restricted inference through an authorized local CLI profile; no external workspace mount and no native shell/tool privileges implied. |
| cli_agent | Explicit least-privilege workspace access through a local CLI profile. Requires a workspace reference and access mode. |

The provider model and mode are explicit; do not substitute a default
model, credentials, endpoint, CLI profile, or different mode. A Runner may
advertise only what it can actually support. local_profile and
lease_reference are opaque resolution references, not tokens or host
paths. Resolve a lease reference only inside the authorized lease and
execution identity. Keep resolved credentials out of descriptors, durable
job queues, results, logs, artifact contents, and the model prompt.

Tool grant references are claims to revalidate before each affected action,
not a permission grant by themselves. A schema, tool definition, or prompt
cannot grant shell, filesystem, network, or CLI-native permissions. Require
explicitly configured profiles and executor capability, and fail closed
where it cannot provide the requested isolation.

Artifact references contain a relative logical path, byte count and
lowercase SHA-256. The path is not URL encoded or a host mount path. Validate
it and map it under the authorized root without accepting symlink escapes,
ambiguous filesystem names, duplicate logical paths, or undeclared outputs.
Verify type, observed byte count and digest before promoting output.
Validation of these manifests alone is not a filesystem safety boundary.

## Control and settlement

Control messages carry the same job key, attempt ID and digest. Apply
revisions monotonically within the authenticated attempt. A valid current
continue observation includes a lease expiry in Unix seconds. A cancel or
fence cannot extend the lease. Stop on authorization or lease loss and do not
promote results after the attempt is fenced. A controller also verifies the
correlation and checks its own generation, scope, artifact and output
contracts before accepting outputs. Ignore already-applied controls and do
not let an older update undo a newer fence. Revision numbers are not
authorization; the controller must authenticate controls separately.

Job receipts are durable and use a stable receipt ID across delivery
retries. Apply a matching receipt at most once; receipt re-delivery may not
start work again or meter a second charge. A conflicting receipt never
replaces an accepted result. In particular:

- completed contains output and the observed provider/model. This is not
  application approval or confirmation that the artifact passes the
  controller's content/technical checks.
- failed is a known failure. Preserve an available quota category, provider
  HTTP code, model step and reset timestamp. Do not invent a hard quota
  reset from an ordinary request-rate limit or if the provider omits it.
- cancelled is a confirmed cancellation, not an unknown provider outcome.
- approval_required represents a real pause for approval, with a controller
  reference. It does not execute the proposed action.
- unknown means that the provider/tool outcome is unclear. Do not blindly
  replay, assume no charge, or accept artifacts from this result. The
  controller may create a separately identified deliberate attempt only
  when policy allows it.

Record usage as reported. A missing value is unknown, not zero; do not add
both step increments and attempt totals. The optional usage in a receipt
is the attempt total. Input cached/uncached fields are portions of input,
not separate amounts to add to input_tokens. Cache writes or reasoning can
overlap provider-reported totals; do not infer unreported amounts. Output
usage and elapsed time are not billing confirmation. Report quota retry
timestamps in Unix seconds, durations in milliseconds.

## Cross-client vectors

execution.schema.json uses JSON Schema Draft 2020-12.
execution-fixtures.json supplies exact UTF-8 string values, digest vectors
including Vietnamese text, and outcome validation cases usable from any
language. Its negative cases start from a named valid message and replace
the listed fields (set), or remove them (remove). request_set shallowly
replaces decoded descriptor fields, then the harness serializes and
recomputes the digest so the failure tests descriptor validation rather
than a stale digest. To check the vectors in the Runner checkout with the
Python jsonschema validator:

    python -B -m unittest discover -s tests -p test_execution_contract.py -v

A passing fixture suite establishes only the envelope/digest semantics.
Separate controller and Runner tests must prove durable submission and
refresh races, stale-attempt fencing, approval enforcement, no cross-client
credential or file access, provider-specific readiness, and end-to-end
behavior.

### Native model default (Runner 0.1.3+)

A `cli_agent` or `cli_inference` offer for Codex or compatible Claude may carry
`provider.model: null` (an explicit JSON null, not an empty string, wildcard ID, or omitted field).
Only a matching locally authorized wildcard profile can admit it. A finite
model allowlist cannot authorize an unresolved native choice. Direct Claude
and AGY still require model-specific sandbox acceptance: their scoped poll
reports verified concrete models, not unrestricted default authorization.
API inference and lease-based credentials require a concrete model.

The CLI does not receive `--model` or a model RPC field for a default choice;
all existing native permission and sandbox controls remain active. The
receipt reports the actual effective model if trustworthy provider evidence
exists. For native CLI streams that do not disclose it, the explicit model
field is null; attempt usage remains independently reported. Null cannot
complete a pinned request. Controllers should gate null offers on
`runner_version >= 0.1.3`; unchanged concrete-model requests and receipts
remain compatible with existing controllers.
