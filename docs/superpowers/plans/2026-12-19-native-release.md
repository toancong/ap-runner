# Native release delivery implementation plan

- [ ] Exercise the package and real systemd drain on a hosted pull request. Publish only for a
  reviewed main-line tag, with a checksum and signed GitHub build provenance.
- [ ] First exercise update safety with a fake service manager (failed verification,
  drain timeout, healthy update, safe rollback, and unsafe rollback refusal).
- [ ] Add a bounded API staging service and an updater using the existing Runner
  drain, one per-invocation clean exit, and the authenticated heartbeat check.
  Preserve state and skip rollback if compatibility has not been reviewed.
- [ ] Document setup and native acceptance via a server terminal. Do not create
  a tag, deploy to any host, or claim CLI/NsJail readiness in pull-request CI.
