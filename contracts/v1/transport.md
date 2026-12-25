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
