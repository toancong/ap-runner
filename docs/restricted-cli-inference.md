# Restricted CLI JSON inference pilot

The same authenticated HTTPS JSON job/lease/receipt path can run a single
`cli_inference` job via Codex (`codex`), Claude Code (`claude`), or Antigravity
(`agy`). These are driver IDs distinct from API drivers. The selected mode,
profile, driver and model must match the operator's command. There is no API
fallback and no `cli_agent` workspace support in this pilot.

1. As the intended dedicated service account, install the CLI from its vendor
   and establish a normal subscription login in a dedicated mode-0700 home.
   Do not reuse a personal home, enable custom hooks/plugins, or import a
   different account's keyring. Login and upgrades are operator operations.
2. Create a private local file containing the executable, dedicated home and
   exact output of that executable's `--version` (no token or URL):

   ```json
   {
     "driver": "claude",
     "executable": "/opt/provider-tools/bin/claude",
     "home": "/var/lib/provider-session",
     "version": "<replace with the exact CLI version output>"
   }
   ```

3. Save the file with
   `ap-runner configure-cli-provider --state STATE --profile PROFILE --file FILE`.
   Enrollment is unchanged. In staging, run
   `ap-runner controller-json-once --state STATE --alias ALIAS --profile PROFILE --driver claude --model EXACT_MODEL`.
   Use a canonical model ID, not a model alias. The controller must send the
   same values with `resolution.type: local_profile`; the old API path is unchanged.

One local binding remains single-slot; the existing registration-only
heartbeat still does not advertise provider availability. The child gets a
minimal environment, a private scratch directory and no controller credentials
or inherited provider API keys; prompts travel on stdin. Its deadline is
bounded by the existing lease guard. Preflight and protocol mismatches fail
closed without accepting an artifact. The controller still validates the
structured candidate against its own schema before promotion. Codex and
Antigravity treat the requested output token limit as prompt guidance.

Provider flags and event validation are not OS-level workspace isolation.
This pilot is for a trusted installation and dedicated subscription profile,
not arbitrary programs or remote shell. The existing API-only systemd unit is
unchanged. Before opting into staging, confirm the expected login from inside
the actual service context, never from the operator's shell alone. If a vendor
needs a login store the service cannot access, do not relax home protection or
switch to API automatically. The automated tests use synthetic protocol
fixtures, not vendor accounts or sandbox certification.
