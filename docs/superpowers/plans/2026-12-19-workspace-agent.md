# Workspace agent pilot implementation plan

**Goal:** Support a distinct, opt-in `cli_agent` route for a locally pinned Codex profile, never an inference fallback.

- [ ] Prove admission accepts a fresh-only scratch workspace and rejects host paths, grants and input artifacts.
- [ ] Bind execution to a root-managed NsJail policy and a dedicated fresh workspace. Invoke the official CLI in workspace-write mode; accept only bounded JSON actually written to the output file.
- [ ] Keep the existing authenticated lease, fencing and idempotent receipt. Reject uncertain/missing output rather than rerunning.
- [ ] Check fixtures for workspace admission, file safety, fail-closed behavior, and previous API/CLI paths. Native isolation and real provider sessions are separate acceptance gates.
