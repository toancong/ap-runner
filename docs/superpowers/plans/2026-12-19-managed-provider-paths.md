# Managed provider paths implementation plan

**Goal:** For an authenticated remote job, require the operator-owned NsJail boundary regardless of provider execution mode.

1. Pin the local jail profile, build commands centrally, and only bind per-attempt job inputs/output and the approved executable. No remote mount paths, credentials in argv, host-home or controller-state mount, or host fallback.
2. Require the API child to open the staged config and job through its jailed paths. Produce a bounded result, and preserve the lease, durable receipt and uncertain-outcome semantics.
3. Route CLI preflight and inference through the same outer jail. For native workspace jobs, retain each provider's inner sandbox and fail closed if it cannot be guaranteed.
4. Regress missing policy and mode admission. Distinguish failure-path checks, real sandbox with synthetic responder, and live provider acceptance.
