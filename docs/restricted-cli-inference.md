# Restricted CLI JSON inference

The authenticated HTTPS JSON job/lease/receipt path recognizes a single
`cli_inference` job via Codex (`codex`), Claude Code (`claude`), or Antigravity
(`agy`). Codex uses its reviewed restricted profile; Claude supports the restricted tool-free direct invocation where the operator profile and native compatibility checks permit it, or an optional gateway. AGY tool-free inference is not claimed because its documented headless controls do not guarantee that all native tools are disabled. This adapter fails closed rather than promoting an inference request into an agent job. The selected mode,
profile, driver and model must match the operator's command. There is no API
fallback. This is the tool-free inference route, not the separately provisioned
workspace agent mode.

1. Install the CLI using the vendor’s instructions and integrate it with a
   reviewed managed profile. For Codex subscription inference use its dedicated
   in-jail session. Claude can use its dedicated managed session with the supported tool-free invocation, or an explicitly selected gateway. Do not reuse a personal home or import another account’s keyring.
2. Create a private local file containing the executable, dedicated home and
   exact output of that executable's `--version` (no token or URL). Paths
   are absolute **inside** the jail, never mounts of host homes/executables:

   ```json
   {
     "driver": "claude",
     "executable": "/usr/bin/claude",
     "home": "/home/provider",
     "version": "<replace with the exact CLI version output>"
   }
   ```

3. Save the file with
   `ap-runner configure-cli-provider --state STATE --profile PROFILE --file FILE`.
   Enrollment is unchanged. In staging, run
   `ap-runner controller-json-once --state STATE --alias ALIAS --profile PROFILE --driver claude --model EXACT_MODEL`.
   Use a canonical model ID, not a model alias. The controller must send the
   same values with `resolution.type: local_profile`. The selected profile
   must also have a root-managed NsJail policy. Without it the job is refused
   instead of running the executable on the host.

One local binding remains single-slot; the existing registration-only
heartbeat still does not advertise provider availability. Every vendor command
(version, account checks, inference, cleanup) is invoked inside NsJail. The
child gets a private `/workspace`, a minimal environment and no controller
credentials or inherited provider API keys; prompts travel on stdin. Its deadline is
bounded by the existing lease guard. Preflight and protocol mismatches fail
closed without accepting an artifact. The controller still validates the
structured candidate against its own schema before promotion. The CLI receives the requested output token limit as prompt guidance, not a billing limit.

Provider flags and event validation govern the tool-free protocol; NsJail
is the additional outer OS boundary. This pilot is for a trusted installation
and dedicated subscription profile, not arbitrary programs or remote shell. Before opting into staging, confirm the expected login from inside
the actual service context, never from the operator's shell alone. If a vendor
needs a login store the service cannot access, do not relax home protection or
switch to API automatically. The automated tests use synthetic protocol
fixtures, not vendor accounts or sandbox certification.

An isolated in-jail home is not evidence that shell or file tools cannot read
vendor login material. Do not enroll a workspace agent until its operator
profile/broker demonstrably separates account credentials from those tools.
