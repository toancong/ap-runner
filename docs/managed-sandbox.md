# Managed sandbox deployment

## First milestone: a container boundary

Use `deploy/compose.managed.yml` as the Compose source for a dedicated
staging application. On a Compose orchestrator, including Coolify, the
Docker host selected as the destination must already have a reviewed
`runsc` runtime registered. This repository does not configure the host or
install the runtime from inside a container. See the upstream
[Docker runtime guide](https://gvisor.dev/docs/user_guide/quick_start/docker/)
and the [Coolify Compose guide](https://coolify.io/docs/applications/builds/docker-compose).

The service explicitly requests `runsc`; missing runtime is a deployment
failure, never a signal to fall back to the default runtime. It is non-root,
read-only, drops all capabilities, mounts no host directories or Engine
socket, and has no published port. Restrict controller/provider egress on
the deployment network independently; this manifest is not an egress filter.

The example runs a bounded API JSON worker session, not an always-on daemon
or a workspace-execution service. After the job/idle bound or a drain it
exits intentionally and does not auto-restart. For the first rehearsal,
prepare the profile and enrollment on the **same disposable named state
volume and Compose project** using the operator commands in [the staging
runbook](deployment.md) with the managed Compose file. Then start the bounded
worker from the chosen orchestrator. Keep enrollment tokens on stdin; use a
separately approved staging credential and do not commit an env file.
Do not copy an existing state volume from another deployment.

Before allowing a real staging job, an authorized host operator checks:

```sh
docker info --format '{{json .Runtimes}}' | python3 -c \
  'import json,sys; sys.exit(0 if "runsc" in json.load(sys.stdin) else 1)'
RUNNER_MODEL=fixture-model docker compose -f deploy/compose.managed.yml config --quiet
```

While the bounded service is running, use the exact container ID shown by
the destination orchestrator. Inspect only fields needed for the check,
never its environment, credentials or logs:

```sh
set -o pipefail
docker inspect --type container --format \
'{"runtime":{{json .HostConfig.Runtime}},"user":{{json .Config.User}},"active":{{json .State.Running}},"privileged":{{json .HostConfig.Privileged}},"read_only":{{json .HostConfig.ReadonlyRootfs}},"cap_drop":{{json .HostConfig.CapDrop}},"cap_add":{{json .HostConfig.CapAdd}},"security_opt":{{json .HostConfig.SecurityOpt}},"pid_mode":{{json .HostConfig.PidMode}},"ipc_mode":{{json .HostConfig.IpcMode}},"network_mode":{{json .HostConfig.NetworkMode}},"port_bindings":{{json .HostConfig.PortBindings}},"devices":{{json .HostConfig.Devices}},"mounts":{{json .Mounts}},"memory":{{json .HostConfig.Memory}},"pids_limit":{{json .HostConfig.PidsLimit}}}' \
  "$RUNNER_CONTAINER_ID" | python3 deploy/check_managed.py
```

A pass verifies the recorded **container** boundary. It does not prove
per-job isolation, safe egress, credential isolation between jobs, or
compatibility with a provider CLI's own sandbox.

## Next milestones: per-job execution and provider compatibility

1. Define Runner-owned workload policy and a per-job backend. Keep host
   provisioning separate from the control container. A native NsJail backend
   is an independent deployment option, not something enabled by adding
   privileges to this Compose file. Reject jobs if no supported isolated
   backend is available.
2. Test each provider/version against its intended backend. Keep the
   provider's own sandbox when compatible. If the combination is not proven,
   report unsupported and do not silently change modes.
3. Before enabling workspace jobs, verify scoped mounts, no access to
   unrelated credentials or workspaces, default-deny network policy,
   enforced CPU/memory/PID limits, cancellation/timeout and cleanup after
   restart. Treat capability discovery and successful execution as separate
   readiness checks.

Do not use privileged mode, unconfined profiles, host namespaces or the
Engine socket to make a nested sandbox launch. No workspace or nested CLI
execution is enabled by this milestone.
