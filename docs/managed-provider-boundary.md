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
also applies to API profiles). The Runner process rejects untrusted files and never creates or rewrites a host policy. The separate [setup helper](managed-setup.md) can provision an offline baseline as an administrator. The
operator must review and verify the policy before enabling a profile:
use a dedicated root filesystem, new mount/user/PID namespaces,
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
and a trusted TLS CA path for allowed API endpoints. Managed networking is described below. The resolved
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

## Managed rootless networking

The runner creates a fresh user/network namespace for every remote attempt,
including CLI preflight and execution. The parent must be the dedicated
non-root service account. A lifetime pipe owns the namespace keeper and,
when enabled, slirp4netns. The runner opens namespace descriptors before
launch, joins those exact namespaces using nsenter, and instructs NsJail
not to replace the network namespace. It does not disable NsJail's own
user, mount or PID namespace or the provider's inner sandbox. The total
attempt deadline includes network provisioning. A missing or failed
helper/policy does not trigger host execution.

Install administrator-vetted unshare, nsenter, slirp4netns (tested target
1.2.1), nftables, /dev/net/tun and enable unprivileged user namespaces
according to local distribution policy. Do not grant the runner root,
host network privileges or broad AppArmor exceptions. The operator must
verify the jail uses a **nested user namespace** with no capabilities over
the network-owning namespace, no inherited socket, no host /proc or
device mounts, and no replacement executable. Do not use profiles that
disable these protections. The native service sends termination to the main Runner for drain and forcibly terminates remaining control-group processes only at its stop deadline. Kernel/apparmor incompatibility
is a hard failure, not a reason to disable the boundary.

Policy lives in root-owned, non-writable
`/etc/ap-runner/network-profiles/<profile>.json`. Unknown fields,
invalid addresses and untrusted configuration fail closed. Missing policy
means offline. Explicit offline policy:

```json
{"mode":"offline"}
```

For an API profile, the administrator may explicitly choose `{"mode":"public_internet"}` instead of a proxy. The same default-deny firewall blocks host routes, private, link-local, reserved and metadata destinations; only public IPv4 HTTP/HTTPS and approved DNS are enabled. This is not a provider-domain allowlist. If public upload is inappropriate, retain the restricted proxy mode.

An API-only restricted profile can specify
`{"mode":"provider_proxy","address":"PUBLIC_IPV4_OF_OPERATOR_PROXY","port":3128}`
(replace the address with the real fixed public IPv4, not a hostname).
This is **not** a general internet mode. The runner installs default-deny
IPv4/IPv6 output/input/forward nftables chains inside the fresh namespace
before starting slirp4netns. The only new connection permitted is TCP to
that proxy IP and port. No local DNS, IPv6, direct provider access or
host loopback forwarding. The API worker is given only the non-secret
HTTP_PROXY/HTTPS_PROXY address. The SDK must honor it; no direct fallback
is permitted.

The operator must run a dedicated trusted proxy which restricts CONNECT
and HTTP requests to approved provider destinations, resolves names itself,
rejects private/reserved/metadata destinations after resolution and blocks
DNS rebinding, redirects to disallowed targets, arbitrary tunneling and
non-provider requests. The proxy must not require secrets in the proxy URL.
Do not enable the profile until this policy and TLS verification have been
validated. The runner enforces the proxy endpoint, not the remote domain
allowlist. Never put a shared unrestricted proxy here.

### Experimental Codex subscription inference

Codex single-step JSON inference has an experimental subscription
credential boundary. Direct Codex agent execution has a [separate native profile](managed-setup.md). Gateway-backed Codex and Claude workspace jobs use the
[CLI gateway policy](managed-workspace-agent.md) with an ephemeral CLI home.
Claude and Antigravity subscription credentials stay outside remote jobs.
Each network policy authorizes its own execution routes.

Pin `codex-cli 0.179.0`, `/usr/local/bin/codex` (or
`/usr/bin/codex`) and `/home/provider` in the local CLI profile.
The dedicated CLI login home is provisioned by the administrator inside
the managed jail; use only a dedicated subscription login, never the
operator's personal home. For a live run, the operator provisions a
private writable dedicated Codex home at `/home/provider/.codex`
so Codex can own login and refresh. Do not share that directory between
independent runner service identities. Within a single service state
the runner serializes subscription attempts. No token is extracted,
copied to a workspace, forwarded in argv/env or passed to a controller.
No unsupported internal auth-token RPC is used. The documented Sign in with
ChatGPT integration for external apps has its own OAuth authorization and
refresh lifecycle; it is not an export mechanism for an existing CLI login.
A broker for native agents would need a supported authorization contract,
separate trusted credential process and isolated tools, and independent
acceptance. Do not use a broker that returns raw subscription tokens to
model-controlled commands. This PR does not implement a credential broker.

The approved named permission profile restricts native sandbox reads to
a minimal runtime and the workspace, explicitly denies the provider
home and /proc, disables sandbox networking, clears the subprocess
environment inheritance and disables hooks/plugins. An outer-jail
readable, synthetic `/home/provider/.codex/runner-isolation-sentinel`
must be installed by the operator (never put secrets in it).
Every attempt verifies positive workspace reads and denial of the synthetic
credential marker, including through proc-root aliases. The runner's trusted
outer launcher measures its own PID namespace inside the same NsJail launch
before exec of Codex. It rejects the runner's PID namespace. The inner probe
must report a different PID namespace, with `/proc/self`, PID 1 and the
shell all reporting that same inner namespace. Missing, malformed, shared,
or inherited `/proc` evidence fails closed. Merely reading `/proc/1` in a
fresh child namespace, or its process name being `codex`, does not identify
the credential-holding process. The `/proc` permission denial remains in
the named profile; do not rely on it as the process boundary.

The standalone `codex sandbox` probe is followed by a separate measurement
on the actual app-server invocation: before account/read and before any
model input, a fixed `command/exec` probe using `permissionProfile` must
return matching inner evidence and exit zero. Unsupported RPC or profile
syntax fails closed; no legacy fallback. The subsequent thread must also
confirm the same named active profile. Codex 0.179.0 emits
`remoteControl/status/changed` after initialization. Accept only an explicit
`disabled` status with a null `environmentId`; reject active, pending, missing
or malformed state both before and during inference. Never enable remote
control. Unknown notifications remain fail-closed. Diagnostic errors contain
only fixed known protocol names or a short SHA-256 method fingerprint, never
provider notification parameters, installation IDs, account data or raw RPC
messages. This tests the real app-server
command path, not every possible native tool or a compromised provider. The original inference-only
tool disabling and strict RPC native-activity rejection remain.
This is not a proof for unrestricted native tool use or a substitute
for reviewing the administrator-owned jail and provider settings.

For online inference, only the explicitly different local policy
`{"mode":"codex_inference_proxy","address":"PUBLIC_IPV4_OF_OPERATOR_PROXY","port":3128}`
can be used. The same fixed endpoint firewall applies. The proxy must
restrict destinations to the exact Codex service/auth endpoints required
for the dedicated account and preserve TLS checks. No arbitrary token
export or host-network fallback. This feature is still experimental
until real acceptance passes; the default offline policy is sufficient
for the credential canary without login or network.

Run the real offline canary as the dedicated non-root account after
provisioning a non-secret marker at the above location and an offline
`codex.json` network policy:
`cargo test --locked --lib real_codex_credential_boundary -- --ignored`.
This checks both standalone and actual app-server command paths without
account/read or model inference. A missing marker, unsupported RPC or
permission-profile syntax, shared PID namespace, inherited proc view, or
sandbox failure must fail the test. Do not weaken filesystem or network
policy to make it pass. The upstream default is PID isolation but proc mount
fallback can retain the outer proc view; the runner refuses that fallback.
The precise behavior of the pinned CLI on the target kernel must be verified.
After the offline canary, test effective thread profile, native tool denial,
absence of inherited credential file/socket descriptors, and proxy enforcement
using a synthetic account fixture; only then enroll a dedicated subscription
account for a live JSON inference. Never report readiness just from unit tests.

The existing API credential pipe remains the only API credential transport.

### Validation gates (before production use)

- Normal CI: strict policy parsing, reserved proxy targets, default-deny
  rules, existing controller/receipt regressions.
- Run `cargo test real_offline_namespaces_are_distinct -- --ignored`
  under the dedicated non-root account on the target kernel; verify
  independent namespace IDs, successful pinned namespace entry and
  keeper cleanup. This test is intentionally not claimed by ordinary CI.
- Real positive API canary: administrator-owned proxy allows only a
  synthetic HTTPS endpoint; verify worker receives valid JSON and
  controller receives the exact receipt. Confirm SDK proxy use.
- Real negative canaries: direct internet, host loopback, controller,
  LAN/metadata, DNS, IPv6, proxy disallowed CONNECT and attempts by a
  nested jail to change nftables or create raw sockets must fail.
  Check two simultaneous attempts, then stop one; the other must remain
  isolated. Verify cleanup on normal result, timeout, lost lease, helper
  failure and service SIGKILL/restart, including no surviving job processes
  or helper network access. Check partial startup cleanup.
- Credential canary: API secret not present in argv, environment, files,
  logs or result. Codex credential canary, effective profile and actual provider readiness
  require independent acceptance. Native workspace use requires a separate
  gateway and a live test of its provider's native tools.

Migration: existing managed jail profiles now default to offline. Previous
manually configured network access will not be inherited. Enrollment,
controller transport, local execution and the wire contract are unchanged.
This draft foundation is not production-ready until the real Linux and
provider acceptance gates above pass.
