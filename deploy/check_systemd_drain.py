"""Hosted Linux test of real systemd signal, exit status, and journal correlation."""
import subprocess
import tempfile
import time
from pathlib import Path

import native_update as update


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="runner-systemd-test-") as tmp:
        fixture = Path(tmp) / "fixture.py"
        fixture.write_text(
            "import signal, time\n"
            "def drain(*_):\n"
            "    print('Acknowledged receipts: 1; drained: true.', flush=True)\n"
            "    raise SystemExit(0)\n"
            "signal.signal(signal.SIGTERM, drain)\n"
            "open(__file__ + '.ready', 'w').close()\n"
            "while True: time.sleep(1)\n",
            encoding="utf-8",
        )
        update.UNIT = Path(tmp).name + ".service"
        try:
            subprocess.run(
                ["systemd-run", "--quiet", "--unit", update.UNIT, "--service-type=exec",
                 "--property=Restart=no", "--property=RemainAfterExit=yes", "/usr/bin/python3", str(fixture)],
                check=True, timeout=35,
            )
            # The fixture registers SIGTERM before writing this private readiness file.
            deadline = time.monotonic() + 10
            while not fixture.with_suffix(".py.ready").exists() and time.monotonic() < deadline:
                time.sleep(0.1)
            if not fixture.with_suffix(".py.ready").exists():
                raise RuntimeError("systemd fixture did not become ready")
            update.NativeUnit(drain_seconds=15).drain()
            print("Pass: matching systemd invocation settled without forced stop.")
        finally:
            subprocess.run(["systemctl", "stop", update.UNIT], check=False, timeout=30)
