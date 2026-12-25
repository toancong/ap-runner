# Remote execution implementation plan

Pinned foundation: 41cb5e8d7efb2ec372b07aa40c46608f3f72a19a.
Keep the existing v1 registration, scoped polling, renewal, durable identity and receipt fencing. Do not introduce a new queue, storage service, or provider harness.

## Work and verification
1. Add bounded, lease-authorized input/download and output/upload for explicitly declared paths. Use the registered controller origin only, streaming files from per-attempt scratch; reject symlinks, hardlinks, ambiguous paths, mismatched hash/length and unlisted output. Retry transfer identity, not execution. Add optional content type to manifest without changing legacy fields. Test using a loopback controller with real bytes.
2. Wire staging and collection into existing managed workspace execution; keep the old JSON path and fail closed for unsupported modes. Document contract and synthetic transport fixtures.
3. Wire the existing API SDK tool bridge to the same active lease and grant-scoped remote controller; verify catalog, approval stop, revocation, no replay on uncertain side effects. Use native supported CLI MCP only when isolation can be demonstrated; no controller credentials in the jail.
4. Resolve lease credential references only through the registered controller and operator-controlled endpoint policy; pass credentials by private pipe, never persist. Keep runner-local profiles.
5. Preserve known provider outcome and usage, distinguish unknown from known failures, include approval reference and structured metadata only when established.
6. Verify regression, wire fixtures, controlled process and transfer tests, real runtime acceptance suite (explicit opt-in), CI. Document implementation and unverified live conditions. Existing compatibility and all security invariants remain mandatory.

Runtime resource and retention hardening belong to the subsequent workstream; operator observability and deployment acceptance are separate. No controller-specific business semantics.
