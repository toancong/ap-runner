# Runner v1 registration and rotation

The Runner owns this interface. Each application implements a controller adapter under a configurable HTTPS base ending in /runner/v1/. For same-host development only, HTTP is also accepted for localhost, 127.0.0.1 and [::1]. The Runner pins localhost to loopback addresses and refuses proxies, redirects, and other HTTP hosts. Bind development controllers to loopback; use HTTPS for staging and production. Local aliases are not authorization claims.

| Request | Body fields | Success |
| --- | --- | --- |
| POST enroll | version, enrollment_token | session.schema.json |
| POST session | version, registration_id, request_id, refresh_token | session.schema.json |

Requests and responses use JSON. The controller binds credentials to the issuing registration. Tokens never belong in logs, query strings, execution envelopes, prompts, artifacts or process arguments. Later authenticated endpoints use the access token as a Bearer credential. Expiries are Unix seconds; refresh expiry must not precede access expiry.

The controller consumes a one-use, expiring enrollment token atomically. An initially lost enrollment response is not recovered by this first slice: revoke the orphan registration and issue a new token. Normal daemon restart must not need a new enrollment token.

Before refreshing, the Runner persists the request ID. The controller rotates credentials atomically; an exact retransmission may return the same successor only while that successor is still current and valid. The Runner saves the successor before exposing the access token. One binding's revocation must not invalidate another binding. APIs do not authorize work by alias or by untrusted payload IDs.

Enrollment and session rotation alone do not grant work or prove provider readiness. The registration-only heartbeat and authenticated lease/receipt exchange are separate from registration; see [transport](transport.md) and [execution](execution.md). The registration-only heartbeat retains zero capacity, zero active jobs and empty providers. The runtime may use the same envelope with nonzero admitted capacity and active claim count. Configured capacity is an independent local upper bound; the advertised value may be lower because of verified local prerequisites, account contention or protocol limits. Controllers accepting this envelope must enforce independent admission per registration; active may temporarily exceed capacity after a configured reduction. Legacy controllers rejecting the expanded heartbeat with HTTP 400/422 receive the original zero-capacity envelope and retain single-claim polling. The empty providers list does not assert readiness. A controller implementing atomic profile-scoped admission may include the optional boolean `scoped_poll: true` in its heartbeat acknowledgement (see [transport](transport.md)); absence preserves the original poll request. Do not advertise this extension without implementing its matching and concurrent-lease semantics.
