# Runtime security and reliability

## Current implementation

The existing root-owned NsJail profiles, native inner sandboxes, dedicated
service identity and network policy remain authoritative. Remote execution never
falls back to the host. The controller cannot set host mounts or jail flags.

The filesystem state store now opens and validates descriptors without following
links, bounds reads and atomic writes to the same 16 MiB, and preserves the old
record on write failure. Locks are private, single-link files. Local queue
admission uses a no-replace rename. A parent observes child exit before reaping
its PID, kills the remaining owned group, and never signals a recycled PID.

After an accepted controller receipt, persist the exact acknowledgment before
clearing its ticket. Keep unacknowledged, rejected, approval-pending and
uncertain receipts. A bounded maintenance sweep compacts acknowledged known
results after retention to the immutable job/attempt/request identity, receipt
ID, outcome, and canonical receipt digest. An identical compacted offer is
never executed again. Conflicting attempts or receipts remain rejected. Old
records without an acknowledgment have no invented acknowledgment date.

Scratch roots are private, separate from the job-visible inner directory, and
hold a lease lock outside that directory. Transfer cancellation/failure retains
private artifacts for operator diagnosis; the existing lease/controller
fencing still governs promotion, not these local files. Success cleans them.
A bounded sweep reclaims aged, unlocked scratch and abandoned atomic-write
temporaries without following links. This is not an automatic retry of execution.

## Operator limits

These variables belong to the Runner service environment, not job input.

| Setting | Default | Effect |
|---|---:|---|
| RUNNER_MIN_FREE_DISK_BYTES | 67108864 | Minimum available bytes on both state and scratch filesystems before new claims |
| RUNNER_MIN_FREE_MEMORY_BYTES | 134217728 | Minimum host/cgroup v2 memory headroom |
| RUNNER_MIN_FREE_PIDS | 8 | Minimum cgroup v2 process/thread headroom if a limit is visible |
| RUNNER_WORKSPACE_MAX_BYTES | 805306368 | Checked per-workspace logical byte ceiling, including staged inputs |
| RUNNER_MAX_OUTPUT_BYTES | existing bounded output contract | May lower each existing output ceiling, never raise it |
| RUNNER_ARTIFACT_MAX_BYTES | 536870912 | Per-direction artifact transfer budget |
| RUNNER_ARTIFACT_TRANSFER_SECONDS | 120 | Per-transfer deadline |
| RUNNER_RECEIPT_RETENTION_SECONDS | 604800 | Retention of acknowledged known request/result bodies |
| RUNNER_WORKSPACE_RETENTION_SECONDS | 86400 | Retention for unlocked interrupted/failed scratch |

The pressure gate does not introduce a global capacity pool. Each alias keeps
its own configured slots. Under pressure the effective capacity is limited to
already active jobs, and no new claims start; receipt recovery continues.
An unavailable or invalid resource check fails closed for new admission.

The workspace quota is checked before/during/after execution with a bounded
non-following directory traversal; it is not a hard filesystem quota or an
atomic disk reservation. Keep the service's hard filesystem/cgroup limits in
place. A burst can exceed a checked limit before the next sample: in that case
execution is interrupted and outcome remains uncertain, not replayed.

The existing administrator-owned NsJail profile supports per-process CPU time,
address space, file size and file descriptor limits. New profiles accept
validated setup options `--job-cpu-seconds`, `--job-address-space-mib`,
`--job-file-mib`, and `--job-max-cpus` (CPU affinity count, not a rate).
The binary's `setup` forwards them for the default profile; the reviewed
`deploy/managed_setup.py apply --profile NAME ...` supports named profiles.
Existing operator policies are preserved, and a mismatched requested override
fails instead of silently replacing them. The default 128 MiB per-file jail
limit is independent of the 512 MiB aggregate artifact direction budget;
configure a new or reviewed profile with a larger file limit for large video
outputs. The systemd unit provides
aggregate hard memory/process limits and a bounded scratch tmpfs. Use systemd
drop-ins (e.g. `MemoryMax`, `TasksMax`, optional `CPUQuota`, and
`TemporaryFileSystem=/tmp:rw,nosuid,nodev,size=...,mode=1777`) to size these
host budgets for the configured aliases; these are hard aggregate limits,
not shared slot assignment. Use reviewed root-owned jail configuration for
advanced per-attempt limits, not
controller input. For optional hard per-attempt aggregate limits, configure an administrator-
delegated writable cgroup v2 child with the cpu, memory and pids controllers
enabled (for a systemd deployment use a reviewed delegation drop-in and a
dedicated empty subtree). Supply `--job-cgroup-parent` and one or more of
`--job-cgroup-pids`, `--job-cgroup-memory-mib`, `--job-cgroup-cpu-ms`
to new-profile setup. NsJail creates the job cgroup and applies kernel
limits; there is no host-root cgroup default and no mounting of cgroups into
the job. Missing delegation must fail launch/Doctor rather than fall back.
This advanced option requires the real Linux acceptance below; aggregate
service limits must not be misreported as per-attempt kernel limits. Use the upstream
NsJail configuration schema for the exact installed release:
https://github.com/google/nsjail/blob/master/config.proto.

## Verification

Run `cargo test --locked --all-targets` and the contract/deployment Python
suites. The tests distinguish deterministic receipt/concurrency/cleanup checks
from ignored explicit real Linux and billable provider acceptance. The latter
must be run on a provisioned service host; a skipped acceptance job is not PASS.
See the existing real managed deadline, lease-stop, crash-recovery, isolation
and network tests and the remote-execution acceptance guide.

### Explicit Linux disk-full acceptance
Use a disposable small tmpfs and the exact service-readable Rust library test
binary (as in the managed-host CI acceptance job). The test refuses a normal
large or non-separate filesystem and never writes outside its own temp tree.

```sh
mnt=$(mktemp -d /var/tmp/runner-full.XXXXXX)
sudo mount -t tmpfs -o size=4m,mode=0700,uid=$(id -u ap-runner),gid=$(id -g ap-runner) tmpfs "$mnt"
sudo -u ap-runner env RUNNER_TEST_DISK_FULL_ROOT="$mnt" /path/to/managed-runtime-tests --ignored --exact state::real_full_state_filesystem_preserves_previous_record
sudo umount "$mnt"
rmdir "$mnt"
```

The optional managed-host offline job also runs the real workspace quota
interruption test. The default all-targets run executes the isolated-process
resource-pressure check (no new polls, durable receipt still delivered) and
real /dev/full ENOSPC writer check; those are not substitutes for this explicit
disposable-filesystem or live NsJail acceptance.

### Optional delegated cgroup acceptance

Make an explicitly delegated, writable child of the Runner service cgroup
with cpu, memory and pids controllers enabled; it must contain no internal
processes. Set the path in `RUNNER_TEST_CGROUP_PARENT` and provision a
disposable offline profile with:

```sh
sudo python3 -I deploy/managed_setup.py apply --profile resource-cgroup \
  --job-cgroup-parent "$RUNNER_TEST_CGROUP_PARENT" \
  --job-cgroup-pids 16 --job-cgroup-memory-mib 256 --job-cgroup-cpu-ms 500
sudo -u ap-runner env RUNNER_TEST_CGROUP_PARENT="$RUNNER_TEST_CGROUP_PARENT" \
  /path/to/managed-runtime-tests --ignored --exact managed_jail::lifecycle_runtime::real_managed_aggregate_cgroup_limits_are_applied
```

The test observes an actual jail process in its own cgroup, checks kernel
pids/memory/CPU settings and normal-exit removal. Never switch the daemon to
root or give the jailed process access to the cgroup tree to make this pass.
On a host that cannot delegate safely, keep the default nonroot policy and
hard service limits; advanced per-attempt cgroup acceptance remains pending.
