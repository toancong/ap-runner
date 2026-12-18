"""Operator-side check of selected runtime metadata; never prints its input."""
import json
import sys

EXPECTED = frozenset((
    "runtime", "user", "active", "privileged", "read_only", "cap_drop",
    "cap_add", "security_opt", "pid_mode", "ipc_mode", "network_mode",
    "port_bindings", "devices", "mounts", "memory", "pids_limit",
))
LIMIT = 128 * 1024


def check(record):
    if not isinstance(record, dict) or set(record) != EXPECTED:
        return ["missing or unexpected runtime evidence"]
    errors = []
    def need(condition, error):
        if not condition:
            errors.append(error)
    need(record["runtime"] == "runsc", "expected the explicit runsc runtime")
    need(record["user"] == "65532:65532", "expected the dedicated non-root user")
    need(record["active"] is True, "container is not running")
    need(record["privileged"] is False and record["read_only"] is True,
         "expected non-privileged execution and a read-only root")
    need(record["cap_drop"] == ["ALL"] and record["cap_add"] in (None, []),
         "all capabilities must be dropped")
    options = record["security_opt"]
    need(isinstance(options, list) and any(x in options for x in (
        "no-new-privileges", "no-new-privileges:true", "no-new-privileges=true"
    )) and all(isinstance(x,str) and "unconfined" not in x.lower() for x in options),
         "privilege escalation and unconfined profiles are not allowed")
    need(record["pid_mode"] in ("", "private") and record["ipc_mode"] in ("", "private"),
         "host or shared process namespaces are not allowed")
    net = record["network_mode"]
    need(isinstance(net,str) and bool(net) and net not in ("host","none")
         and not net.startswith("container:") and record["port_bindings"] in (None, {}),
         "host networking, shared namespaces, and published ports are not allowed")
    need(record["devices"] in (None, []), "host devices are not allowed")
    need(type(record["memory"]) is int and 0 < record["memory"] <= 256 * 1024 * 1024
         and type(record["pids_limit"]) is int and 0 < record["pids_limit"] <= 64,
         "memory and PID limits must be enforced")
    mounts = record["mounts"]
    need(isinstance(mounts, list) and all(isinstance(x,dict) for x in mounts)
         and [x for x in mounts if x.get("Type") == "volume" and x.get("Destination") == "/var/lib/runner"
              and x.get("RW") is True] and all(
         (x.get("Type") == "volume" and x.get("Destination") == "/var/lib/runner")
         or (x.get("Type") == "tmpfs" and x.get("Destination") == "/tmp") for x in mounts)
         and len({x.get("Destination") for x in mounts if isinstance(x.get("Destination"),str)}) == len(mounts),
         "only the dedicated state volume and /tmp tmpfs are allowed")
    return errors


def main():
    try:
        raw = sys.stdin.buffer.read(LIMIT + 1)
        errors = check(json.loads(raw)) if len(raw) <= LIMIT else ["metadata exceeded limit"]
    except (ValueError, TypeError, RecursionError):
        errors = ["invalid runtime metadata"]
    if errors:
        for error in errors:
            print(f"managed runtime check failed: {error}", file=sys.stderr)
        return 1
    print("Container runtime checks passed; per-job and provider sandbox readiness are unverified.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
