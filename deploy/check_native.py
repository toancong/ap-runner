"""Offline protocol smoke for a native Runner binary, using loopback and dummy credentials."""

from contextlib import contextmanager
from unittest.mock import patch
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import shutil
from pathlib import Path
import ssl
import stat
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Event, Thread
from time import time

import native_update as update


def certificate(root):
    def run(*args):
        subprocess.run(["openssl", *args], cwd=root, check=True, capture_output=True)

    run(
        "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
        "-subj", "/CN=Synthetic Runner CA",
        "-addext", "basicConstraints=critical,CA:TRUE",
        "-keyout", "ca.key", "-out", "ca.pem",
    )
    run(
        "req", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=localhost",
        "-keyout", "server.key", "-out", "server.csr",
    )
    (root / "tls.ext").write_text(
        "basicConstraints=critical,CA:FALSE\n"
        "extendedKeyUsage=serverAuth\n"
        "subjectAltName=DNS:localhost,IP:127.0.0.1\n",
        encoding="ascii",
    )
    run(
        "x509", "-req", "-in", "server.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
        "-CAcreateserial", "-days", "1", "-extfile", "tls.ext", "-out", "server.pem",
    )
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(root / "server.pem", root / "server.key")
    return context


@contextmanager
def endpoint(routes, context=None):
    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            try:
                size = int(self.headers["Content-Length"])
                if not 0 <= size <= 32_768:
                    raise ValueError("invalid body size")
                data = json.loads(self.rfile.read(size))
                action = routes[self.path]
                body = json.dumps(action(data, self.headers.get("Authorization"))).encode()
            except (AssertionError, KeyError, TypeError, ValueError):
                self.send_error(400)
                return
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        scheme = "http"
        if context:
            scheme = "https"
            server.socket = context.wrap_socket(server.socket, server_side=True)
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"{scheme}://127.0.0.1:{server.server_port}"
        finally:
            server.shutdown()
            thread.join(timeout=5)


def systemd_switch(binary, root, private, args, in_flight, finish, observed):
    """Exercise the released executable, not a mock print, under systemd."""
    root = root.resolve()
    old, new = root / "release-a", root / "release-b"
    for release in (old, new):
        release.mkdir()
        shutil.copy2(binary, release / "ap-runner")
    current = root / "current"
    current.symlink_to(old)
    command = f"{current / 'ap-runner'} controller-json-loop --state {private} " + " ".join(args)
    name = root.name + ".service"
    unit_path = Path("/run/systemd/system") / name
    unit = update.NativeUnit(drain_seconds=12)
    run = update.run

    def release_job_after_signal(*cmd, **kwargs):
        result = run(*cmd, **kwargs)
        if cmd[:2] == ("systemctl", "kill"):
            finish.set()
        return result

    unit_config = f"""[Service]
Type=exec
RemainAfterExit=yes
Restart=no
Environment=SSL_CERT_FILE={root / 'ca.pem'} HOME={root}
ExecStartPre={current / 'ap-runner'} controller-heartbeat --state {private} --alias fixture-alias
ExecStart={command}
"""
    with unit_path.open("x", encoding="utf-8") as config:
        config.write(unit_config)
    try:
        run("systemctl", "daemon-reload")
        with patch.object(update, "UNIT", name):
            run("systemctl", "start", name)
            assert in_flight.wait(timeout=8), "systemd worker never admitted the job"
            assert observed["receipt"] is None, "expected one job still in flight"
            before = unit.show()
            old_pid = int(before["MainPID"])
            assert Path(os.readlink(f"/proc/{old_pid}/exe")) == old / "ap-runner"
            group = run("systemctl", "show", name, "--property=ControlGroup", "--value")
            assert group.startswith("/system.slice/"), f"unexpected test cgroup: {group}"
            group_members = Path("/sys/fs/cgroup" + group, "cgroup.procs")
            old_members = {int(pid) for pid in group_members.read_text().split()}
            assert old_pid in old_members
            with patch.object(update, "run", side_effect=release_job_after_signal):
                update.activate(current, new, unit, None)
            assert current.resolve() == new
            assert not any(Path(f"/proc/{pid}").exists() for pid in old_members), "old service left processes"
            assert observed["receipt"] and observed["calls"] == 1
            assert observed["heartbeat"] == 3, "each startup must perform an authenticated heartbeat"
            unit.drain()
    finally:
        finish.set()
        run("systemctl", "stop", name)
        unit_path.unlink()
        run("systemctl", "daemon-reload")


def check(binary, root, *, systemd=False):
    private = root / "state"
    context = certificate(root)
    request = {
        "mode": "api_inference",
        "provider": {
            "driver": "openai-compatible",
            "model": "fixture-model",
            "resolution": {"type": "local_profile", "ref": "fixture-profile"},
        },
        "input": "Select A or B.",
        "limits": {"timeout_ms": 5_000, "max_steps": 1, "max_output_tokens": 64},
        "output": {
            "kind": "json",
            "json_schema": {
                "type": "object",
                "properties": {"choice": {"enum": ["A", "B"]}},
                "required": ["choice"],
                "additionalProperties": False,
            },
        },
    }
    raw = json.dumps(request, separators=(",", ":"))
    correlation = {
        "job_key": "job-a",
        "attempt_id": "attempt-a",
        "request_sha256": hashlib.sha256(raw.encode()).hexdigest(),
    }
    offer = {"version": 1, "type": "job_offer", "request_json": raw, **correlation}
    observed = {"heartbeat": 0, "calls": 0, "receipt": None, "renewal": None}
    in_flight, finish = Event(), Event()
    polls = []
    registration, proof = "fixture-registration", "fixture-proof"
    session = {"generation": 0}

    def authorized(auth):
        assert auth == f"Bearer fixture-access-{session['generation']}"

    def rotate():
        session["generation"] += 1
        generation = session["generation"]
        return {
            "version": 1, "registration_id": registration,
            "credential_generation": generation, "token_type": "Bearer",
            "access_token": f"fixture-access-{generation}",
            "refresh_token": f"fixture-refresh-{generation}",
            "access_expires_at": int(time()) + 600,
            "refresh_expires_at": int(time()) + 3_600,
        }

    def enroll(data, auth):
        assert auth is None and session["generation"] == 0
        assert data == {"version": 1, "enrollment_token": "fixture-one-use"}
        return rotate()

    def refresh(data, auth):
        assert auth is None and data["version"] == 1
        assert data["registration_id"] == registration and data["request_id"]
        assert data["refresh_token"] == f"fixture-refresh-{session['generation']}"
        return rotate()

    def heartbeat(data, auth):
        authorized(auth)
        assert data["version"] == 1 and data["registration_id"] == registration
        assert data["capacity"] == 0 and data["active"] == 0 and data["providers"] == []
        observed["heartbeat"] += 1
        return {"version": 1, "registration_id": registration, "poll_after_seconds": 15}

    def poll(data, auth):
        authorized(auth)
        polls.append(data)
        assert data == {"version": 1, "registration_id": registration}
        claim = None if observed["receipt"] else {
            "offer": offer, "lease_token": proof, "lease_expires_at": int(time()) + 90,
        }
        return {"version": 1, "claim": claim}

    def renew(data, auth):
        authorized(auth)
        revision = data["revision"]
        assert data == {
            "version": 1, "registration_id": registration, "lease_token": proof,
            "revision": revision, **correlation,
        }
        expected = 0 if observed["renewal"] is None else observed["renewal"]["revision"]
        assert revision == expected
        control = {
            "version": 1, "type": "job_control", "revision": revision + 1,
            "action": "continue", "lease_expires_at": int(time()) + 90, **correlation,
        }
        observed["renewal"] = control
        return control

    def receive(data, auth):
        authorized(auth)
        assert data["version"] == 1 and data["registration_id"] == registration
        assert data["lease_token"] == proof and observed["renewal"]
        receipt = data["receipt"]
        assert receipt["type"] == "job_receipt" and receipt["outcome"] == "completed"
        assert receipt["result"] == {"json_value": {"choice": "A"}}
        assert all(receipt[key] == value for key, value in correlation.items())
        assert observed["receipt"] is None
        observed["receipt"] = receipt
        return {"version": 1, "accepted": True}

    def infer(data, _auth):
        assert data["model"] == "fixture-model"
        assert not data.get("tools")
        observed["calls"] += 1
        in_flight.set()
        assert finish.wait(timeout=4), "test did not release the in-flight provider"
        return {
            "id": "fixture-response", "object": "chat.completion", "created": int(time()),
            "model": "fixture-model",
            "choices": [{
                "index": 0, "message": {"role": "assistant", "content": '{"choice":"A"}'},
                "finish_reason": "stop",
            }],
            "usage": {"prompt_tokens": 21, "completion_tokens": 5, "total_tokens": 26},
        }

    def cli(command, *args, token=None):
        result = subprocess.run(
            [str(binary), command, "--state", str(private), *args],
            input=token, text=True, capture_output=True, timeout=25, cwd=root,
            env={"SSL_CERT_FILE": str(root / "ca.pem"), "HOME": str(root)},
        )
        if result.returncode:
            raise RuntimeError(f"{command} failed: {result.stderr.strip()}")
        assert "fixture-one-use" not in (result.stdout + result.stderr)
        return result.stdout

    routes = {"/runner/v1/" + name: action for name, action in [
        ("enroll", enroll), ("session", refresh), ("heartbeat", heartbeat),
        ("poll", poll), ("renew", renew), ("receipt", receive),
    ]}
    with endpoint(routes, context) as controller, endpoint({"/v1/chat/completions": infer}) as api:
        profile = root / "profile.json"
        profile.write_text(
            json.dumps({"driver": "openai-compatible", "url": api + "/v1", "key": "fixture-key"}),
            encoding="utf-8",
        )
        profile.chmod(0o600)
        alias = ("--alias", "fixture-alias")
        cli("configure-provider", "--name", "fixture-profile", "--file", str(profile))
        cli("controller-enroll", *alias, "--url", controller + "/runner/v1/", token="fixture-one-use\n")
        cli("controller-heartbeat", *alias)
        args = (*alias, "--profile", "fixture-profile", "--driver", "openai-compatible",
                "--model", "fixture-model")
        if systemd:
            systemd_switch(binary, root, private, args, in_flight, finish, observed)
            assert stat.S_IMODE(private.stat().st_mode) == 0o700
            assert observed["receipt"] and observed["calls"] == 1
            print("Pass: real systemd switched the native Runner after one settled HTTPS job.")
            return
        with subprocess.Popen(
            [str(binary), "controller-json-loop", "--state", str(private), *args],
            cwd=root, env={"SSL_CERT_FILE": str(root / "ca.pem"), "HOME": str(root)},
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        ) as worker:
            try:
                assert in_flight.wait(timeout=15), "provider call was never admitted"
                worker.terminate()
                finish.set()
                stdout, stderr = worker.communicate(timeout=20)
                assert worker.returncode == 0, stderr
                assert "Acknowledged receipts: 1; drained: true." in stdout.splitlines(), stdout
            finally:
                finish.set()
                if worker.poll() is None:
                    worker.kill()
        assert len(polls) == 1, "worker claimed again after drain"
        cli("controller-json-once", *args)
        assert stat.S_IMODE(private.stat().st_mode) == 0o700
        assert stat.S_IMODE((private / "binding-fixture-alias.json").stat().st_mode) == 0o600
        assert observed["heartbeat"] == 1 and observed["calls"] == 1 and observed["receipt"]
        print("Pass: TLS enrollment, heartbeat, lease renewal, one JSON receipt, one synthetic API call, and SIGTERM drain with no new claim.")


if __name__ == "__main__":
    if not __debug__:
        sys.exit("Run this smoke with Python assertions enabled.")
    if len(sys.argv) != 2 and (len(sys.argv) != 3 or sys.argv[2] != "--systemd"):
        sys.exit("usage: python3 deploy/check_native.py PATH_TO_RUNNER [--systemd]")
    with TemporaryDirectory(prefix="runner-native-") as directory:
        check(Path(sys.argv[1]).resolve(strict=True), Path(directory), systemd=len(sys.argv) == 3)
