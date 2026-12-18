# Runner v1: poll, lease proof and terminal receipt

The Runner repository owns these envelopes. Both endpoints are HTTPS JSON
POSTs relative to the controller's configured base ending in /runner/v1/.
Use the active access token in the Authorization: Bearer header on both.
No automatic redirects, credential logging or changes of controller origin
are permitted. The trusted controller determines the app/workspace/tenant
scope bound to each registration; registration_id is a correlation field,
not an authentication claim.

## POST poll

Body: {"version":1,"registration_id":"test-registration-a"}.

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

This bounded transport slice does not renew leases: Controllers must
budget a lease for the allowed execution and settlement, and the Runner
rejects a lease already expired on receipt. Controllers must not assign
new work on expired leases; the Runner must not promote incomplete outputs.
A future renewing daemon would need a separate agreed control loop.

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
which can be validated in any client language. The wire-size limits and
lease-expiry comparison are protocol checks beyond schema shape. Schema
success does not authorize execution, prove a lease exists, validate an
LLM result, or implement receipt deduplication.
