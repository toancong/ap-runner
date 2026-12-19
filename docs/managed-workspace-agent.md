# Managed workspace-agent pilot
The controller v1 JSON command supports three distinct modes. This opt-in
pilot accepts `cli_agent` for a locally pinned Codex driver/model/profile,
with `workspace: {"ref":"job-scratch","access":"read_write"}`. The name is a
capability selector, not a path or persistent workspace. Driver/profile/model
are still operator-selected. No controller input files, tool grants, arbitrary
command, absolute workspace path or fallback are accepted.

The agent must actually read the staged `request.json` and write
`result.json` using its native workspace tools. Chat output does not count.
A managed jail receives a new private workspace per attempt. The Runner
returns one bounded, duplicate-key-free JSON object, not arbitrary host files;
the controller must independently apply its schema/business validation.
The single dispatch limit is per controller job, not a count of native tool
turns. Runtime and result size are bounded; native token usage is unreported.
The receipt model is the operator-pinned selection, not provider attestation.

## Local administrator prerequisite
This is not enabled by the inference-only profile, default unit, or an
enrollment token. Run as a dedicated non-root user. Install NsJail at
`/usr/bin/nsjail` and place the local config at
`/etc/ap-runner/cli-agents/<profile>.cfg`; the files and ancestors must
be administrator-owned and not writable by group or others. Install the
official CLI as `/usr/bin/codex` inside a vetted dedicated runtime root.
Do not bind the host root, controller state, Docker socket, arbitrary
home directories or a human's keyring into that runtime. Provide only an
approved dedicated session or a credential broker that keeps provider
credentials out of native tool subprocesses. A CLI that requires exposing
credentials to the tools is not an approved profile. Use separate mount,
PID, user and network isolation, gated provider egress, no retained
capabilities, and bounded disk, processes, memory and CPU. The Runner
does not provision these host policies or credentials.

The native CLI keeps its workspace-write sandbox with shell network disabled;
if it cannot initialize inside the outer jail, the attempt fails without
disabling either layer. If the policy or jail binary is unavailable, the
Runner returns `managed_agent_unavailable`. A missing or unsafe result
after successful exit is `invalid_workspace_result`. Lease loss or an
uncertain process exit is never silently replayed. Test the selected service
identity, credential separation, namespace cleanup, and real provider before
enablement. This pilot does not enable workspace-agent mode for other drivers.
