# Standalone Runner v1 Implementation Plan

**Goal:** Deliver an independently deployable Rust runtime for multiple controllers.

**Architecture:** The Runner owns the versioned wire interface and portable fixtures. Controllers adapt their own authorization and workflows to it. The daemon uses outbound HTTPS and does not expose an execution listener.

## Implementation and verification

- [x] Publish controller registration, session rotation, heartbeat and execution envelopes with portable validation vectors.
- [x] Keep persistent identities per controller. Test credential replay after a lost response and ensure revoking one binding does not change another.
- [x] Demonstrate opt-in, bounded API text inference against a synthetic controller and provider. Record the exact offer before starting; persist the result and lease proof before posting the receipt. Test dropped responses with one provider call per synthetic job.
- [ ] Implement the production daemon: scoped capacity, atomic claim, lease renewal, cancellation and bounded draining, receipt delivery and safe retention.
- [ ] Validate API and CLI adapter capabilities. Distinguish adapter discovery, credential readiness and successful inference. Keep workspaces, credentials, tool grants and artifact verification isolated; deny unsupported modes and implicit fallback.
- [ ] Publish operator documentation and complete cross-controller tests with generic fixtures. Use hosted Rust CI for regressions and explicitly controlled environments for live credentials.
- [ ] Verify two controller bindings concurrently, revoke one during work, and confirm the other stays intact. Test lease loss, restart before/after receipt acceptance, and network failure. Never replay uncertain provider or tool activity implicitly.

Public fixtures contain only synthetic identities, workloads and reserved example hosts. Controller-specific integration details stay outside this repository.
