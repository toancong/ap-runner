"""Real two-stage bootstrap regression on a disposable supported Linux host.

Run as root after installing the signed distro debootstrap/keyring packages.
Uses a private temporary rootfs under /root, never the installed Runner image.
No NsJail, provider credentials, systemd service or controller is needed.
"""
import os
import platform
import subprocess
import tempfile
from pathlib import Path

import managed_setup as setup


def check():
    if os.geteuid() != 0:
        raise RuntimeError("real bootstrap acceptance needs a disposable root-capable host")
    distribution = setup.distro(Path("/etc/os-release").read_text(), platform.machine())
    missing = "ap-runner-ci-intentionally-nonexistent-package"
    # A failing APT install must not publish a runtime, must preserve its logs,
    # and must permit a new attempt without manual rootfs repair.
    with tempfile.TemporaryDirectory(prefix="runner-bootstrap-ci-", dir="/root") as directory:
        setup.RUNTIME = Path(directory)
        root = setup.RUNTIME / "rootfs"
        log_parent = setup.RUNTIME / "bootstrap-logs"
        try:
            try:
                setup.rootfs(distribution, create=True, packages=(missing,))
            except subprocess.CalledProcessError:
                pass
            else:
                raise RuntimeError("unexpected success for a nonexistent package")
            assert not root.exists()
            assert not any(p.name != "bootstrap-logs" for p in setup.RUNTIME.glob("bootstrap-*"))
            attempts = list(log_parent.iterdir())
            assert len(attempts) == 1
            assert (attempts[0] / "debootstrap.log").stat().st_size > 0
            apt_log = (attempts[0] / "apt-install.log").read_text(errors="replace")
            assert missing in apt_log and "Unable to locate package" in apt_log, apt_log[-4000:]
            print("PASS: real APT failure retained logs and did not publish an image.", flush=True)

            setup.rootfs(distribution, create=True)
            marker = root / ".runner-managed-image"
            inode = marker.stat().st_ino
            assert marker.read_text().strip() == distribution.codename
            assert (root / "usr/sbin/policy-rc.d").read_text() == "#!/bin/sh\nexit 101\n"
            assert (root / "etc/resolv.conf").read_text() == "# No direct DNS in managed mode.\n"
            assert not (root / "runner-bootstrap-ca.crt").exists()
            assert not any(p.name != "bootstrap-logs" for p in setup.RUNTIME.glob("bootstrap-*"))
            # The successful attempt cleans its logs; the earlier failure is
            # still available for diagnosis. Namespace mounts must not appear
            # under this tree in the parent.
            assert list(log_parent.iterdir()) == attempts
            mountinfo = Path("/proc/self/mountinfo").read_text()
            assert directory not in mountinfo
            setup.rootfs(distribution, create=True)
            assert marker.stat().st_ino == inode
            print("PASS: real fresh setup, recovery, repeated setup and mount cleanup.", flush=True)
        except BaseException:
            # The disposable test directory is cleaned on exit; show retained
            # failure diagnostics in CI without printing unrelated host files.
            if log_parent.exists():
                for path in sorted(log_parent.glob("attempt-*/*.log")):
                    print(f"--- {path.name} (tail) ---", flush=True)
                    print(path.read_text(errors="replace")[-6000:], flush=True)
            raise


if __name__ == "__main__":
    check()
