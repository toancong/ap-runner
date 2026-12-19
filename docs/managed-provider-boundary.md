# Managed remote provider boundary

All authenticated remote execution routes require an administrator-provisioned
NsJail profile. `api_inference`, `cli_inference`, and enabled `cli_agent`
profiles share the outer launch boundary. A missing profile or unavailable
trusted executable returns `managed_agent_unavailable` without executing the
provider. There is no host fallback. Independent enrollment, heartbeat, and
the local development queue are not remote provider jobs and are not managed
by this path. Do not expose direct local commands as a service.

The service uses a dedicated non-root identity. Install the vetted NsJail
binary at `/usr/bin/nsjail` and provision a root-owned configuration under
`/etc/ap-runner/cli-agents/<profile>.cfg` (the historical directory name
also applies to API profiles). The Runner rejects untrusted files and
does not create, grant privileges to, or rewrite a host policy. The
operator must review and verify the policy before enabling a profile:
use a dedicated root filesystem, new mount/user/PID/network namespaces,
minimal capabilities, approved egress, read-only toolchain and task-appropriate
CPU, memory, file and process limits. Do not configure a replacement executable or pre-mount executable FD in the profile. Never mount the host root, accounts'
homes, controller state, sockets or keyrings. Test the actual service
identity and verify cleanup on cancellation. A CLI profile must preserve
the provider's own sandbox for tool execution; the outer jail is not a
fallback for a disabled or failed inner sandbox.

## API job files

Each attempt creates an isolated private scratch directory outside the
controller's wire protocol. The launcher injects the exact local Runner
executable read-only at `/runner-bin`, only that job's request read-only in `/runner-input`, and a writable
`/runner-output` for the bounded result. The root filesystem must contain
the executable's runtime loader/libraries, any expected mount points,
and a trusted TLS/DNS path for allowed API endpoints. The resolved
configuration, including any API credential, reaches the worker only over a
bounded private stdin pipe. It is not staged on disk or included in argv,
request, receipt or inherited environment.
The provider URL and credentials remain pinned local settings; a remote
controller cannot choose a file, executable, namespace or environment.

## Acceptance

- Missing-policy tests validate an authenticated lease/receipt and zero
  provider calls. They do not claim NsJail actually ran.
- A positive synthetic run needs the real managed service identity and
  policy; verify separate namespaces, allowed synthetic endpoint, blocked
  out-of-policy access, result digest and exact receipt, and cleanup on
  cancellation. Continue to reject jobs when the policy fails to start.
- A live provider test is a separate step. Require both layers for native
  CLI tools, and never mark a provider version as ready from a fixture
  or a successful launcher exit alone.
