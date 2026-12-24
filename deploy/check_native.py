"""Exercise a native Runner against a disposable controller and synthetic API witness."""

import argparse
from contextlib import contextmanager
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from ipaddress import IPv4Address
import json
import os
from pathlib import Path
import re
import secrets
import ssl
import stat
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Event, Thread
from time import time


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


class FixtureHttpError(Exception):
    def __init__(self, status):
        self.status = status


@contextmanager
def endpoint(routes, context=None, *, address="127.0.0.1"):
    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            try:
                size = int(self.headers["Content-Length"])
                if not 0 <= size <= 32_768:
                    raise ValueError("invalid body size")
                data = json.loads(self.rfile.read(size))
                action = routes[self.path]
                body = json.dumps(action(data, self.headers.get("Authorization"))).encode()
            except FixtureHttpError as error:
                self.send_error(error.status)
                return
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

    with ThreadingHTTPServer((address, 0), Handler) as server:
        scheme = "http"
        if context:
            scheme = "https"
            server.socket = context.wrap_socket(server.socket, server_side=True)
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"{scheme}://{address}:{server.server_port}"
        finally:
            server.shutdown()
            thread.join(timeout=5)


def check(binary, root, *, profile_name, provider_bind, expect_no_policy):
    private = root / "state"
    context = certificate(root)
    request = {
        "mode": "api_inference",
        "provider": {
            "driver": "openai-compatible",
            "model": "fixture-model",
            "resolution": {"type": "local_profile", "ref": profile_name},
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
    observed = {"heartbeat": 0, "legacy_fallback": 0, "calls": 0, "receipt": None, "renewal": None}
    in_flight, finish = Event(), Event()
    heartbeat_in_flight, release_heartbeat = Event(), Event()
    pause_heartbeat = Event()
    receipt_statuses, receipt_attempts = [], []
    terminal_conflict = Event()
    polls = []
    scripted_offers = []
    scripted_results = []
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
        assert data["active"] == 0 and data["providers"] == []
        if data["capacity"] != 0:
            # Simulate a legacy controller, preserving its explicit rejection
            # of the expanded heartbeat and checking the attempted capacity.
            assert data["capacity"] == 1
            observed["legacy_fallback"] += 1
            raise FixtureHttpError(400)
        observed["heartbeat"] += 1
        if pause_heartbeat.is_set():
            heartbeat_in_flight.set()
            assert release_heartbeat.wait(timeout=10)
        return {"version": 1, "registration_id": registration, "poll_after_seconds": 15}

    def poll(data, auth):
        authorized(auth)
        polls.append(data)
        assert data == {"version": 1, "registration_id": registration}
        claim = None if observed["receipt"] or terminal_conflict.is_set() else {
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
        assert receipt["type"] == "job_receipt"
        if expect_no_policy:
            assert receipt["outcome"] == "failed"
            expected = ("probe_policy_denied", "validation") if offer["job_key"] == "job-unapproved" else ("managed_agent_unavailable", "runtime")
            assert receipt["error"] == {"code": expected[0], "category": expected[1], "recovery": "operator_action"}
            assert "result" not in receipt and "usage" not in receipt
        else:
            assert receipt["outcome"] == "completed"
            assert receipt["result"] == {"json_value": {"choice": "A"}}
        assert all(receipt[key] == value for key, value in correlation.items())
        assert observed["receipt"] is None
        receipt_attempts.append(receipt)
        if receipt_statuses:
            status = receipt_statuses.pop(0)
            if status == 409:
                terminal_conflict.set()
            raise FixtureHttpError(status)
        observed["receipt"] = receipt
        if scripted_offers:
            scripted_results.append(receipt)
            next_offer = scripted_offers.pop(0)
            correlation.update({key: next_offer[key] for key in correlation})
            offer.update(next_offer)
            observed["receipt"] = observed["renewal"] = None
        return {"version": 1, "accepted": True}

    def infer(data, _auth):
        assert data["model"] == "fixture-model"
        assert not data.get("tools")
        observed["calls"] += 1
        assert not expect_no_policy, "missing managed policy must prevent all provider calls"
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
    with endpoint(routes, context) as controller, endpoint(
        {"/v1/chat/completions": infer}, address=provider_bind,
    ) as api:
        profile = root / "profile.json"
        profile.write_text(
            json.dumps({"driver": "openai-compatible", "url": api + "/v1", "key": "fixture-key"}),
            encoding="utf-8",
        )
        profile.chmod(0o600)
        alias = ("--alias", "fixture-alias")
        cli("configure-provider", "--name", profile_name, "--file", str(profile))
        cli("register", *alias, "--capacity", "1", "--url", controller + "/runner/v1/", token="fixture-one-use\n")
        cli("controller-heartbeat", *alias)
        args = (*alias, "--profile", profile_name, "--driver", "openai-compatible",
                "--model", "fixture-model")
        if expect_no_policy:
            # Continuous service draining during registration heartbeat must not
            # initiate a new poll after the signal, even if no job was claimed.
            cli("configure", *args)
            pause_heartbeat.set()
            with subprocess.Popen([str(binary), "daemon", "--state", str(private)],
                    cwd=root, env={"SSL_CERT_FILE": str(root / "ca.pem"), "HOME": str(root)},
                    stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as worker:
                try:
                    assert heartbeat_in_flight.wait(timeout=10), "continuous loop did not heartbeat"
                    worker.terminate()
                    # Give the worker's signal select a chance to observe TERM
                    # before completing the deliberately stalled heartbeat.
                    from time import sleep
                    sleep(0.15)
                    release_heartbeat.set()
                    stdout, stderr = worker.communicate(timeout=15)
                    assert worker.returncode == 0, stderr
                    assert "Runner drained." in stdout.splitlines(), stdout
                    assert not polls, "new poll started after the drain signal"
                finally:
                    release_heartbeat.set()
                    if worker.poll() is None:
                        worker.kill()
            pause_heartbeat.clear()
            cli("controller-json-once", *args)
            assert len(polls) == 1
            assert stat.S_IMODE(private.stat().st_mode) == 0o700
            assert observed["heartbeat"] == 2 and observed["legacy_fallback"] == 0 and observed["renewal"], "unavailable profile must advertise zero, not trigger legacy fallback"
            assert observed["receipt"] and observed["calls"] == 0
            # New independent offer. First exact receipt delivery is transiently
            # unavailable, then the controller declares a terminal conflict.
            correlation["job_key"] = "job-rejected"
            offer["job_key"] = correlation["job_key"]
            observed["receipt"] = observed["renewal"] = None
            receipt_attempts.clear()
            receipt_statuses[:] = [503, 409]
            rejected = subprocess.run([str(binary), "controller-json-once", "--state", str(private), *args],
                cwd=root, env={"SSL_CERT_FILE": str(root / "ca.pem"), "HOME": str(root)},
                capture_output=True, text=True, timeout=25)
            assert rejected.returncode != 0
            # A new binding has its own durable incarnation and slot-zero
            # ticket; legacy top-level paths are retained only for migration.
            binding = json.loads((private / "binding-fixture-alias.json").read_text())
            slot = private / "controller-outboxes" / "fixture-alias" / binding["incarnation"] / registration / "slot-0"
            outbox = slot / "probe-outbox-fixture-alias.json"
            assert outbox.is_file() and stat.S_IMODE(outbox.stat().st_mode) == 0o600
            assert json.loads(outbox.read_text())["registration_id"] == registration
            assert not (private / "probe-outbox-fixture-alias.json").exists()
            cli("controller-json-once", *args)
            assert len(receipt_attempts) == 2 and receipt_attempts[0] == receipt_attempts[1]
            assert not outbox.exists()
            dispositions = list(slot.glob("probe-rejected-fixture-alias-*.json"))
            assert len(dispositions) == 1
            assert json.loads(dispositions[0].read_text()) == {"receipt_id":receipt_attempts[0]["receipt_id"], "http_status":409, "accepted":False}
            cli("controller-json-once", *args)
            assert len(polls) == 3 and observed["calls"] == 0
            # Same service, consecutive approved API and CLI tuples, followed
            # by an unapproved model. None may invoke a provider without its
            # managed profile; policy denial must remain distinguishable.
            terminal_conflict.clear()
            cli_profile = profile_name + "-cli"
            assert not Path("/etc/ap-runner/cli-agents", cli_profile + ".cfg").exists()
            def next_offer(key, descriptor):
                encoded = json.dumps(descriptor, separators=(",", ":"))
                return {"version":1,"type":"job_offer","job_key":key,"attempt_id":key,
                        "request_json":encoded,"request_sha256":hashlib.sha256(encoded.encode()).hexdigest()}
            api_request = dict(request)
            api_request["limits"] = {"timeout_ms":900_000,"max_steps":1,"max_output_tokens":64}
            first = next_offer("job-long-api", api_request)
            cli_req = dict(request)
            cli_req.update(mode="cli_agent", provider={"driver":"codex","model":"fixture-cli-model","resolution":{"type":"local_profile","ref":cli_profile}},workspace={"ref":"job-scratch","access":"read_write"})
            bad = dict(cli_req)
            bad["provider"] = dict(cli_req["provider"],model="unapproved")
            scripted_offers[:] = [next_offer("job-cli", cli_req), next_offer("job-unapproved", bad)]
            correlation.update({key: first[key] for key in correlation})
            offer.update(first)
            observed["receipt"] = observed["renewal"] = None
            allowlist = root / "allowlist.json"
            allowlist.write_text(json.dumps([{"profile":cli_profile,"driver":"codex","model":"fixture-cli-model"}]))
            cli("controller-json-loop", *args, "--additional-profiles", str(allowlist), "--max-jobs", "3", "--interval-seconds", "5", "--max-timeout-seconds", "1200")
            scripted_results.append(observed["receipt"])
            assert [r["job_key"] for r in scripted_results] == ["job-long-api", "job-cli", "job-unapproved"]
            assert [r["error"]["code"] for r in scripted_results] == ["managed_agent_unavailable", "managed_agent_unavailable", "probe_policy_denied"]
            assert observed["calls"] == 0
            print("Pass: TLS enrollment, heartbeat, renewed long job, multi-profile dispatch, managed-policy refusal, zero capacity without a policy, drain before claim, exact receipt retry and terminal conflict recovery; zero provider calls.")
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
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--expect-no-policy", action="store_true", help="prove absent policy denies the job")
    mode.add_argument("--managed-profile", help="use an already-provisioned disposable policy")
    parser.add_argument("--provider-bind", type=IPv4Address, help="synthetic API address reachable from that jail")
    args = parser.parse_args()
    policies = Path("/etc/ap-runner/cli-agents")
    if args.expect_no_policy:
        if args.provider_bind is not None:
            parser.error("the absent-policy check uses loopback only")
        profile = "fixture-no-policy-" + secrets.token_hex(8)
        path = policies / (profile + ".cfg")
        if path.exists() or path.is_symlink():
            parser.error("fixture policy must not exist")
        address = "127.0.0.1"
    else:
        profile = args.managed_profile
        if not re.fullmatch(r"[A-Za-z0-9_-]{1,128}", profile):
            parser.error("invalid managed profile name")
        if os.geteuid() == 0:
            parser.error("run the managed smoke as the disposable non-root Runner user")
        if not Path("/usr/bin/nsjail").is_file() or not (policies / (profile + ".cfg")).is_file():
            parser.error("the managed smoke requires provisioned NsJail and a disposable policy")
        address = args.provider_bind
        if address is None or address.is_unspecified or address.is_multicast:
            parser.error("supply one explicit synthetic API address reachable from the jail")
        address = str(address)
    with TemporaryDirectory(prefix="runner-native-") as directory:
        check(
            args.binary.resolve(strict=True), Path(directory), profile_name=profile,
            provider_bind=address, expect_no_policy=args.expect_no_policy,
        )
