#!/usr/bin/env python3
"""Install an approved Runner release; never build the Runner or reset its state."""
import argparse
import fcntl
import hashlib
import os
import platform
import re
import stat
import subprocess
import tempfile
import time
from pathlib import Path

REPO = "toancong/ap-runner"
WORKFLOW = f"{REPO}/.github/workflows/native-release.yml"
ASSET = "ap-runner-linux-x86_64"
ROOT = Path("/opt/ap-runner")
UNIT = "ap-runner-native.service"
DRAIN_LINE = r"^(Runner drained\.|Acknowledged receipts: [0-9]+; drained: true\.)$"


class UpdateError(Exception):
    pass


def parse_release(tag, source, digest):
    if not (re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", tag)
            and re.fullmatch(r"[a-f0-9]{40}", source)
            and re.fullmatch(r"[a-f0-9]{64}", digest)):
        raise UpdateError("Use a version tag, full lowercase commit SHA and full SHA-256")
    return tag, source, digest


def run(*args, timeout=30):
    try:
        return subprocess.run(args, check=True, timeout=timeout, text=True,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE).stdout.strip()
    except (OSError, subprocess.SubprocessError) as e:
        raise UpdateError(f"{args[0]} {args[1]} failed") from e


def require_release_directory(path):
    info = path.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022 or not info.st_mode & stat.S_IXOTH:
        raise UpdateError(f"Expected a root-owned service-traversable directory: {path}")


def verify_host(binary):
    with binary.open("rb") as source:
        header = source.read(20)
    if platform.system() != "Linux" or platform.machine() != "x86_64" or not (
        header.startswith(b"\x7fELF\x02\x01") and header[18:20] == b"\x3e\x00"
    ):
        raise UpdateError("This release requires Linux x86_64")
    libc = re.fullmatch(r"glibc ([0-9]+)\.([0-9]+)", os.confstr("CS_GNU_LIBC_VERSION") or "")
    symbols = re.findall(r"\bGLIBC_([0-9]+)\.([0-9]+)\b", run("readelf", "--version-info", str(binary)))
    if not libc or not symbols or tuple(map(int, libc.groups())) < max(tuple(map(int, v)) for v in symbols):
        raise UpdateError("Host glibc is incompatible with the approved binary")


def fetch_release(releases, tag, source, digest):
    with tempfile.TemporaryDirectory(prefix=".verified-", dir=releases) as tmp:
        run("gh", "release", "download", tag, "--repo", REPO, "--dir", tmp,
            "--pattern", ASSET, timeout=120)
        binary = Path(tmp) / ASSET
        with binary.open("rb") as payload:
            if hashlib.file_digest(payload, "sha256").hexdigest() != digest:
                raise UpdateError("Downloaded binary differs from the approved SHA-256")
        run("gh", "attestation", "verify", str(binary), "--repo", REPO,
            "--signer-workflow", WORKFLOW, "--source-ref", f"refs/tags/{tag}",
            "--source-digest", source, "--deny-self-hosted-runners", timeout=120)
        verify_host(binary)
        target = releases / tag
        if not target.exists():
            target.mkdir()
            target.chmod(0o755)
        require_release_directory(target)
        installed = target / "ap-runner"
        if installed.exists() or installed.is_symlink():
            if not installed.is_file() or installed.is_symlink():
                raise UpdateError("Installed release is not a regular file")
            info = installed.stat()
            if info.st_uid != 0 or info.st_mode & 0o022 or not info.st_mode & stat.S_IXUSR:
                raise UpdateError("Installed release permissions are unsafe")
            with installed.open("rb") as payload:
                if hashlib.file_digest(payload, "sha256").hexdigest() != digest:
                    raise UpdateError("Refusing to replace an existing version with different bytes")
        else:
            binary.chmod(0o755)
            binary.rename(installed)
        return target


class NativeUnit:
    def __init__(self, drain_seconds=3720):
        self.drain_seconds = drain_seconds

    def show(self):
        keys = ("LoadState", "ActiveState", "SubState", "Result", "MainPID", "InvocationID",
                "ExecMainCode", "ExecMainStatus", "ExecMainStartTimestampMonotonic")
        lines = run("systemctl", "show", UNIT, *(f"--property={k}" for k in keys))
        values = dict(line.split("=", 1) for line in lines.splitlines() if "=" in line)
        if values.get("LoadState") != "loaded" or not all(k in values for k in keys):
            raise UpdateError("Required native Runner unit is not loaded")
        return values

    @staticmethod
    def require_drained(status, invocation, pid):
        if (status["ActiveState"], status["SubState"], status["Result"], status["MainPID"],
                status["ExecMainCode"], status["ExecMainStatus"]) != ("active", "exited", "success", "0", "1", "0"):
            raise UpdateError("Runner did not exit cleanly")
        if not run("journalctl", "--no-pager", "--quiet", "--output=cat", "-n", "1",
                   f"_SYSTEMD_INVOCATION_ID={invocation}", f"_PID={pid}", "--grep", DRAIN_LINE):
            raise UpdateError("No clean drain record for the old Runner invocation")

    def drain(self):
        before = self.show()
        invocation, pid = before["InvocationID"], before["MainPID"]
        if (before["ActiveState"] != "active" or not re.fullmatch(r"[0-9a-f]{32}", invocation)
                or invocation == "0" * 32 or not pid.isdecimal() or int(pid) <= 1):
            raise UpdateError("Cannot establish which active Runner invocation to drain")
        # Unlike systemctl stop, this does not schedule a forced kill at timeout.
        run("systemctl", "kill", "--kill-whom=main", "--signal=SIGTERM", UNIT)
        deadline = time.monotonic() + self.drain_seconds
        while time.monotonic() < deadline:
            now = self.show()
            if now["InvocationID"] == invocation and now["SubState"] == "exited":
                self.require_drained(now, invocation, pid)
                # Nothing remains to kill. Clear RemainAfterExit only after
                # observing proof for that exact main process and invocation.
                run("systemctl", "stop", UNIT)
                return
            if now["InvocationID"] != invocation or now["MainPID"] != pid:
                raise UpdateError("Runner invocation changed during drain")
            time.sleep(1)
        raise UpdateError("Runner drain timeout; current binary was not changed")

    def migrate(self, approved_binary, stable_binary):
        # The old invocation has already drained and stopped. Execute setup
        # from the verified release, never a shell or operator-writable script.
        run(str(approved_binary), "setup", "--runner-binary", str(stable_binary), timeout=1800)

    def start(self, expected):
        # A live process is a host-service check only. Controller sessions connect
        # independently; never treat startup as an authenticated heartbeat.
        run("systemctl", "start", UNIT, timeout=65)
        first = self.show()
        time.sleep(1)
        end = self.show()
        pid = end["MainPID"]
        if (end["ActiveState"] != "active" or not pid.isdecimal() or int(pid) <= 1
                or end["InvocationID"] != first["InvocationID"] or pid != first["MainPID"]):
            raise UpdateError("New Runner did not remain active")
        if Path(os.readlink(f"/proc/{pid}/exe")) != expected:
            raise UpdateError("Running executable is not the approved release")

    def settle_failed_start(self):
        status = self.show()
        if status["ActiveState"] == "active":
            self.drain()
        elif (status["ActiveState"] == "failed" and status["MainPID"] == "0"
              and status["ExecMainStartTimestampMonotonic"] == "0"):
            # Failure before any main process started cannot have admitted a job.
            return
        else:
            raise UpdateError("New Runner may have admitted work; rollback not attempted")


def point_at(current, target):
    with tempfile.TemporaryDirectory(prefix=".activation-", dir=current.parent) as tmp:
        link = Path(tmp) / "current"
        link.symlink_to(target, target_is_directory=True)
        link.replace(current)


def activate(current, target, unit, compatible_prior, migrate_unit=False):
    prior = current.resolve(strict=True)
    if prior == target:
        raise UpdateError("This release is already selected; no restart attempted")
    if compatible_prior and compatible_prior != prior.name:
        raise UpdateError("Reviewed rollback version does not match the current release")
    if migrate_unit and compatible_prior:
        raise UpdateError("Unit entrypoint migration is not eligible for automatic rollback")
    unit.drain()
    if migrate_unit:
        unit.migrate(target / "ap-runner", current / "ap-runner")
    point_at(current, target)
    try:
        unit.start(target / "ap-runner")
    except (UpdateError, OSError) as e:
        if not compatible_prior:
            raise UpdateError("New release failed; rollback compatibility was not approved") from e
        unit.settle_failed_start()
        point_at(current, prior)
        unit.start(prior / "ap-runner")
        raise UpdateError("Rolled back after new release failed its startup check") from e


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("mode", choices=("prepare", "install", "upgrade"))
    p.add_argument("--tag", required=True)
    p.add_argument("--commit", required=True)
    p.add_argument("--sha256", required=True)
    p.add_argument("--rollback-compatible-with")
    p.add_argument("--migrate-unit", action="store_true",
                   help="after draining an older release, install the unified native unit before selecting the binary")
    args = p.parse_args()
    try:
        if os.geteuid() != 0:
            raise UpdateError("Run from a trusted administrator's server terminal")
        tag, source, digest = parse_release(args.tag, args.commit, args.sha256)
        if args.mode != "upgrade" and args.rollback_compatible_with:
            raise UpdateError("There is no prior release for an initial install")
        if args.migrate_unit and (args.mode != "upgrade" or args.rollback_compatible_with):
            raise UpdateError("Unit migration requires upgrade without automatic rollback")
        os.environ.update(PATH="/usr/local/bin:/usr/bin:/bin", LC_ALL="C")
        os.umask(0o077)
        require_release_directory(ROOT.parent)
        if not ROOT.exists():
            ROOT.mkdir()
            ROOT.chmod(0o755)
        require_release_directory(ROOT)
        releases = ROOT / "releases"
        if not releases.exists():
            releases.mkdir()
            releases.chmod(0o755)
        require_release_directory(releases)
        current = ROOT / "current"
        with (ROOT / ".update-lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            if args.mode == "prepare":
                target = fetch_release(releases, tag, source, digest)
                print(f"{tag}: verified executable available at {target / 'ap-runner'}")
                return
            unit = NativeUnit()
            status = unit.show()
            if args.mode == "install":
                if current.exists() or current.is_symlink() or status["ActiveState"] != "inactive":
                    raise UpdateError("Initial install requires no current release and an inactive unit")
            else:
                if not current.is_symlink() or current.resolve(strict=True).parent != releases:
                    raise UpdateError("Current release link does not resolve to the local release store")
                require_release_directory(current.resolve(strict=True))
            target = fetch_release(releases, tag, source, digest)
            if args.mode == "install":
                point_at(current, target)
                unit.start(target / "ap-runner")
            else:
                activate(current, target, unit, args.rollback_compatible_with, migrate_unit=args.migrate_unit)
        print(f"{tag}: verified binary active; inspect controller status and live execution separately")
    except (UpdateError, OSError) as e:
        p.exit(1, f"Runner update not completed: {e}\n")


if __name__ == "__main__":
    main()
