#!/usr/bin/env python3
"""Resumable native installation and two-controller acceptance driver."""
import argparse
import datetime
import getpass
import hashlib
import json
import os
import pathlib
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.parse
import urllib.request

P = pathlib.Path
STEPS = {
    1: "Host dependencies", 2: "Build Runner", 3: "Install and managed setup",
    4: "Sandbox, network and Doctor", 5: "Daemon lifecycle",
    6: "Controller A deployment readiness", 7: "Controller A alias registration",
    8: "Controller A heartbeat and capacity", 9: "Provider authentication and live execution",
    10: "Controller A normal workload", 11: "Controller A artifact and receipt verification",
    12: "Controller B deployment readiness", 13: "Controller B alias registration",
    14: "Controller B heartbeat and capacity", 15: "Controller B capability readiness",
    16: "Controller B human-approved workflow", 17: "Controller B execution and handoff",
    18: "Actual cross-controller execution overlap", 19: "Independent capacity",
    20: "Sandbox isolation and host protection", 21: "Cancel, timeout, retry and recovery",
    22: "Disposable registration revoke and re-register", 23: "Daemon restart recovery",
    24: "Final report",
}
A_STEPS = {6, 7, 8, 10, 11}
B_STEPS = {12, 13, 14, 15, 16, 17}
CROSS = {18, 19, 22, 23}
RUNTIME = P("/opt/ap-runner/managed-runtime")
SERVICE = "ap-runner-native.service"
SHA = re.compile(r"[0-9a-f]{40}")
SAFE = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,63}")
MAX_OUTPUT = 1024 * 1024
STATUSES = {"PASS", "FAIL", "BLOCKED", "SKIPPED", "PENDING_MANUAL"}


def digest(data):
    return hashlib.sha256(data).hexdigest()


def file_hash(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def command(args, timeout=30, data=None):
    """No raw command output or arguments enter the report, even on errors."""
    try:
        result = subprocess.run(args, input=data, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                timeout=timeout, check=False)
        return result.returncode, result.stdout[:MAX_OUTPUT], {
            "exit_code": result.returncode, "stdout_sha256": digest(result.stdout),
            "stderr_sha256": digest(result.stderr)}
    except (OSError, subprocess.TimeoutExpired):
        return -1, b"", {"error": "command unavailable or deadline exceeded"}


def read_json(raw):
    try:
        value = json.loads(raw)
        return value if isinstance(value, dict) else {}
    except (ValueError, UnicodeError):
        return {}


def clean_url(value):
    if not value:
        return None
    u = urllib.parse.urlsplit(value)
    if u.username or u.password or u.query or u.fragment or not u.hostname:
        raise ValueError("URL must be credential-free")
    if u.scheme != "https" and not (u.scheme == "http" and u.hostname in {"localhost", "127.0.0.1", "::1"}):
        raise ValueError("Use HTTPS or loopback HTTP")
    return value


def capacity_verdict(row, expected, now):
    fields = ("configured_capacity", "effective_capacity", "advertised_capacity", "connection",
              "credential_state", "last_heartbeat_at", "claimed", "executing", "capacity_limitation")
    evidence = {k: row.get(k) for k in fields}
    if not row:
        return "BLOCKED", "Alias not registered", evidence
    if row.get("registration") != "enrolled" or row.get("credential_state") != "refresh_not_expired":
        return "BLOCKED", "Registration invalid or expired; inspect controller before replacing", evidence
    if row.get("configured_capacity") != expected:
        return "BLOCKED", "Configured capacity differs; existing policy preserved", evidence
    if row.get("connection") == "connected_legacy":
        return "BLOCKED", "Controller only acknowledges registration heartbeat; upgrade controller capacity contract", evidence
    heartbeat = row.get("last_heartbeat_at")
    if row.get("connection") != "connected" or not isinstance(heartbeat, int) or not 0 <= now-heartbeat <= 180:
        return "BLOCKED", "No fresh capacity-aware heartbeat", evidence
    eff, adv = row.get("effective_capacity"), row.get("advertised_capacity")
    if type(eff) is not int or type(adv) is not int or not 0 < adv <= eff <= expected:
        return "BLOCKED", "No usable advertised capacity; check provider readiness", evidence
    if eff < expected or adv < expected:
        return "BLOCKED", "Effective or advertised capacity is below configured; inspect account or resource limit", evidence
    return "PASS", "Fresh capacity-aware heartbeat; execution overlap is a separate test", evidence


class Run:
    def __init__(self, args):
        self.args = args
        self.report = {"schema": 1, "started": datetime.datetime.now(datetime.timezone.utc).isoformat(),
                       "scope": args.scope, "check_only": args.check_only, "steps": {}}
        self.previous = {}
        self.out = P(args.output).absolute()
        self.out.mkdir(mode=0o700, parents=True, exist_ok=True)
        if self.out.is_symlink() or self.out.stat().st_uid != os.getuid() or self.out.stat().st_mode & 0o077:
            raise ValueError("Report directory must be private and operator-owned")
        if args.resume:
            previous = P(args.resume)
            if previous.is_symlink() or previous.stat().st_uid != os.getuid() or previous.stat().st_mode & 0o077:
                raise ValueError("Resume report must be private and operator-owned")
            self.previous = read_json(previous.read_bytes())
        stamp = datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%dT%H%M%S%fZ")
        self.path = self.out / f"acceptance-{stamp}.json"
        self.log_path = self.out / f"acceptance-{stamp}.log"
        self.log = self.log_path.open("x")
        self.user = "ap-runner"
        self.binary = P(args.binary).absolute()
        self.state = args.state
        self.aliases = [(args.alias_a, args.url_a, args.health_a, args.capacity_a, args.source_a),
                        (args.alias_b, args.url_b, args.health_b, args.capacity_b, args.source_b)]
        self.build = P(args.source_dir).absolute() / "target/release/ap-runner" if args.source_dir else None
        self.status = {}
        self.profile = args.profile
        self.driver = args.driver
        self.doctor_output = b""
        self.source = args.source
        self.report["controller_sources"] = [self.git_source(x[4]) for x in self.aliases]
        self.report["requested_runner_source"] = self.source
        if self.previous:
            self.report["resumed_from_sha256"] = file_hash(P(args.resume))
            self.report["prior_incomplete_step"] = self.previous.get("resume", {}).get("first_incomplete_step")

    def say(self, message):
        print(message, flush=True)
        print(message, file=self.log, flush=True)

    def record(self, n, state, reason, evidence=None):
        assert state in STATUSES
        entry = {"name": STEPS[n], "status": state, "reason": reason, "evidence": evidence or {},
                 "checked_at": datetime.datetime.now(datetime.timezone.utc).isoformat()}
        self.report["steps"][str(n)] = entry
        self.say(f"{n:02d} {state}: {STEPS[n]} — {reason}")
        self.save()

    def save(self):
        tmp = self.path.with_suffix(".tmp")
        with tmp.open("w") as stream:
            json.dump(self.report, stream, ensure_ascii=False, indent=2)
            stream.flush()
            os.fsync(stream.fileno())
        tmp.replace(self.path)

    def approve(self, message):
        if self.args.check_only or not self.args.apply or not sys.stdin.isatty():
            return False
        return input(f"{message} [y/N] ").strip().lower() == "y"

    def ar(self, *args, timeout=45, data=None):
        return command(["sudo", "-n", "-u", self.user, "--", str(self.binary), *args],
                       timeout=timeout, data=data)

    def git_source(self, directory):
        if not directory:
            return None
        rc, raw, _ = command(["git", "-C", directory, "rev-parse", "HEAD"])
        sha = raw.decode(errors="replace").strip()
        rc2, dirty, _ = command(["git", "-C", directory, "status", "--porcelain"])
        return {"checkout_commit": sha, "clean": not dirty, "deployment_verified": False} if rc == rc2 == 0 and SHA.fullmatch(sha) else None

    def observe(self):
        if not self.binary.is_file() or not P(self.state).is_dir():
            self.status = {}
            return {}
        rc, raw, _ = self.ar("status", "--json", "--state", self.state)
        self.status = read_json(raw) if rc == 0 else {}
        self.report["runner"] = {"build_commit": self.status.get("build_commit"),
                                 "version": self.status.get("runner_version"),
                                 "sha256": file_hash(self.binary),
                                 "daemon_running": self.status.get("daemon_running")}
        inventory = self.status.get("integrated_profiles") or []
        if not self.profile:
            candidates = [p for p in inventory if p.get("driver") in {"codex", "claude", "agy"}
                          and p.get("local_prerequisites") is True]
            if self.driver:
                candidates = [p for p in candidates if p.get("driver") == self.driver]
            if len(candidates) == 1:
                self.profile, self.driver = candidates[0]["profile"], candidates[0]["driver"]
        elif not self.driver:
            drivers = {p.get("driver") for p in inventory if p.get("profile") == self.profile}
            if len(drivers) == 1:
                self.driver = drivers.pop()
        return self.status

    def row(self, alias):
        return next((x for x in self.status.get("controllers", []) if x.get("alias") == alias), {})

    def ensure_profile(self):
        self.observe()
        if self.profile and self.driver:
            for p in self.status.get("integrated_profiles") or []:
                if p.get("profile") == self.profile and p.get("driver") == self.driver:
                    # Doctor verifies compatibility against the staged binary, not the host PATH.
                    return True
        if not self.profile or not self.driver or self.driver not in {"codex", "claude", "agy"}:
            return False
        cli = shutil.which(self.driver)
        if not cli or not self.args.source_dir:
            return False
        version = command([cli, "--version"])
        if version[0] != 0:
            return False
        # Setup helper verifies supported vendor executable, version and layout.
        match = re.search(rb"\b[0-9]+\.[0-9]+\.[0-9]+\b", version[1])
        if not match or not self.approve("Integrate the already installed CLI in a new dedicated profile with Internet"):
            return False
        helper = P(self.args.source_dir).absolute() / "deploy/managed_setup.py"
        if not helper.is_file() or not self.source or self.git_source(self.args.source_dir) != {
                "checkout_commit": self.source, "clean": True, "deployment_verified": False}:
            return False
        tracked = command(["git", "-C", self.args.source_dir, "show", "HEAD:deploy/managed_setup.py"])
        if tracked[0] or helper.read_bytes() != tracked[1]:
            return False
        rc, _, ev = command(["sudo", "-n", "python3", "-I", str(helper), "apply",
                             "--profile", self.profile, "--cli", self.driver, "--binary", cli,
                             "--cli-version", match.group().decode(), "--allow-internet"], timeout=1800)
        self.report["profile_integration"] = ev
        return rc == 0

    def host(self):
        required = ["sudo", "systemctl", "python3", "sha256sum"]
        if not self.binary.is_file():
            required += ["cargo", "rustc", "git"]
        missing = [x for x in required if not shutil.which(x)]
        if platform.system() != "Linux" or missing:
            return "BLOCKED", "Linux and missing host tools required", {"missing": missing}
        rc, _, ev = command(["sudo", "-n", "true"])
        if rc and self.approve("Authenticate sudo once for operator-only commands"):
            rc = subprocess.call(["sudo", "-v"])
        return ("PASS", "Required host tools and sudo available", ev) if rc == 0 else ("BLOCKED", "Run sudo -v in the terminal, then resume", ev)

    def build_runner(self):
        self.observe()
        installed = self.status.get("build_commit")
        if self.source and installed == self.source and self.binary.is_file():
            return "PASS", "Installed binary already reports reviewed commit", self.report["runner"]
        if self.binary.is_file() and not self.source and isinstance(installed, str) and SHA.fullmatch(installed):
            self.source = installed
            return "PASS", "Existing binary preserved; exact embedded source observed", self.report["runner"]
        if not self.source or not self.args.source_dir:
            return "BLOCKED", "Supply reviewed --source and clean --source-dir to build, or use a verified release", {}
        source = self.git_source(self.args.source_dir)
        if source != {"checkout_commit": self.source, "clean": True, "deployment_verified": False}:
            return "BLOCKED", "Checkout is not clean or does not match reviewed SHA", source
        prior = self.previous.get("steps", {}).get("2", {}).get("evidence", {})
        if (self.build and self.build.is_file() and prior.get("source_commit") == self.source
                and prior.get("sha256") == file_hash(self.build)):
            return "PASS", "Previously built exact source and binary digest rechecked", prior
        if not self.approve("Build exact reviewed source using cargo build --release --locked"):
            return "PENDING_MANUAL", "Build approval required (use --apply)", source
        env = os.environ.copy()
        env["RUNNER_BUILD_COMMIT"] = self.source
        try:
            result = subprocess.run(["cargo", "build", "--release", "--locked"], cwd=self.args.source_dir,
                                    env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=3600)
            ev = {"source_commit": self.source, "exit_code": result.returncode,
                  "stdout_sha256": digest(result.stdout), "stderr_sha256": digest(result.stderr)}
        except (OSError, subprocess.TimeoutExpired):
            return "FAIL", "Locked build failed or timed out", source
        if result.returncode or not self.build.is_file():
            return "FAIL", "Locked build failed; rerun cargo command locally for private compiler diagnostics", ev
        ev["sha256"] = file_hash(self.build)
        return "PASS", "Exact clean checkout built", ev

    def installation(self):
        self.observe()
        if self.binary.is_file() and self.source and self.status.get("build_commit") != self.source:
            return "BLOCKED", "Existing binary differs; use reviewed native_update.py drain-first release workflow, never overwrite active service", {}
        if not self.binary.is_file():
            build_ev = self.report["steps"].get("2", {}).get("evidence", {})
            if not self.build or not self.build.is_file() or build_ev.get("sha256") != file_hash(self.build):
                return "BLOCKED", "No reviewed built binary", {}
            if not self.approve("Install new Runner binary (no existing binary will be replaced)"):
                return "PENDING_MANUAL", "Installation approval required", {}
            rc, _, ev = command(["sudo", "-n", "install", "-D", "-m", "0755", str(self.build), str(self.binary)])
            if rc:
                return "FAIL", "Binary installation failed", ev
        rc, _, _ = command(["systemctl", "cat", SERVICE])
        marker = RUNTIME / "rootfs/.runner-managed-image"
        exists = (command(["sudo", "-n", "test", "-f", str(marker)])[0] == 0 and
                  command(["id", self.user])[0] == 0 and rc == 0)
        if not exists:
            if command(["systemctl", "is-active", "--quiet", SERVICE])[0] == 0:
                return "BLOCKED", "Active service with incomplete installation; do not change it automatically", {}
            if not self.approve("Run managed setup, preserving existing operator policies"):
                return "PENDING_MANUAL", "Managed setup approval required", {}
            rc, _, ev = command(["sudo", "-n", str(self.binary), "setup"], timeout=3600)
            if rc:
                return "FAIL", "Managed setup failed; review local bootstrap diagnostics", ev
        self.observe()
        if self.source and self.status.get("build_commit") != self.source:
            return "BLOCKED", "Installed Runner build identity could not be verified", {}
        return "PASS", "Managed installation present; sandbox checked separately", self.report.get("runner", {})

    def doctor(self, live=False, tried_login=False):
        if not self.ensure_profile():
            return "BLOCKED", "Select an integrated CLI profile/driver or approve integrating the installed CLI", {}
        argv = ["doctor", "--state", self.state, "--profile", self.profile, "--driver", self.driver, "--mode", "cli_agent"]
        if self.args.online:
            argv.append("--online")
        rc, raw, ev = self.ar(*argv, timeout=90)
        self.doctor_output = raw
        boundary = b"NsJail workspace read/write and host marker checks passed." in raw
        auth = b"Authenticated locally; official account status verified" in raw
        compatible = b"staged in-jail CLI version verified." in raw
        ev.update({"sandbox": boundary, "authenticated": auth, "compatible": compatible,
                   "online_verified": b"HTTPS probe passed" in raw,
                   "native_boundary": b"Native sandbox canary passed." in raw})
        if not live:
            if rc or not boundary or not compatible or (self.args.online and not ev["online_verified"]):
                return "BLOCKED", "Doctor did not prove sandbox, staged compatibility or requested networking", ev
            return "PASS", "Doctor verified managed sandbox and selected runtime", ev
        if not auth:
            if tried_login:
                return "FAIL", "Official login finished but local authentication is still unverified", ev
            if not self.approve("Open vendor's official login in a private terminal"):
                return "PENDING_MANUAL", "Provider login required", ev
            with open("/dev/tty", "r+b", buffering=0) as tty:
                code = subprocess.call(["sudo", "-n", "-u", self.user, "--", str(self.binary),
                                        "cli-auth", "--state", self.state, "--profile", self.profile,
                                        "--driver", self.driver, "--action", "login"], stdin=tty, stdout=tty, stderr=tty)
            if code:
                return "FAIL", "Vendor login failed; no raw authentication output retained", ev
            return self.doctor(live=True, tried_login=True)
        marker = b"Previously verified native models for unchanged runtime: "
        verified = []
        for line in raw.splitlines():
            if marker in line:
                try:
                    verified = json.loads(line.split(marker, 1)[1])
                except ValueError:
                    pass
        model = self.args.model
        if verified and (not model or model in verified):
            return "PASS", "Official local auth and Runner-recorded live verification for unchanged runtime", ev
        if not self.approve("Run one billable native workspace challenge"):
            return "PENDING_MANUAL", "Local auth verified; explicit live model check remains", ev
        if not model:
            model = input("Exact model to verify (as allowed by provider and policy): ").strip()
        if not model or len(model) > 256 or any(ord(c) < 32 for c in model):
            return "BLOCKED", "Exact model required", ev
        rc, raw, ev2 = self.ar(*argv, "--live-model", model, timeout=150)
        ev2["live_workspace_challenge"] = b"Live workspace challenge passed." in raw
        return ("PASS", "Real live workspace challenge passed", ev2) if rc == 0 and ev2["live_workspace_challenge"] else ("FAIL", "Live challenge failed; inspect provider/model access locally", ev2)

    def daemon(self):
        if command(["systemctl", "is-active", "--quiet", SERVICE])[0]:
            if not self.approve("Start the existing managed service"):
                return "PENDING_MANUAL", "Daemon stopped; starting requires approval", {}
            rc, _, ev = command(["sudo", "-n", str(self.binary), "start"], timeout=90)
            if rc:
                return "FAIL", "Service start failed", ev
        self.observe()
        if self.status.get("daemon_running") is not True:
            return "BLOCKED", "Systemd active is insufficient; Runner daemon process not verified", {}
        return "PASS", "Service active and Runner daemon running", {"daemon_running": True}

    def deployment(self, i):
        _, _, health, _, _ = self.aliases[i]
        if not health:
            return "PENDING_MANUAL", "Provide actual controller health URL; deployment is never modified", {}
        try:
            # Do not follow redirects to login pages or to unrelated hosts.
            class NoRedirect(urllib.request.HTTPRedirectHandler):
                def redirect_request(self, *args, **kwargs):
                    return None
            with urllib.request.build_opener(NoRedirect()).open(health, timeout=10) as r:
                data = r.read(65536)
                if r.status == 200 and (data.strip() == b"ok" or read_json(data).get("status") == "ok"):
                    return "PASS", "Controller health endpoint returned explicit ok; deployed revision still requires operator proof", {"http": 200, "body_sha256": digest(data)}
                return "PENDING_MANUAL", "HTTP reachability alone is not deployment readiness; inspect health result", {"http": r.status, "body_sha256": digest(data)}
        except (OSError, ValueError):
            return "BLOCKED", "Controller health endpoint unavailable or authentication required", {}

    def registration(self, i):
        alias, url, _, capacity, _ = self.aliases[i]
        self.observe()
        row = self.row(alias)
        if row:
            if not url:
                return "PENDING_MANUAL", "Existing alias preserved; specify expected controller URL for mismatch check", {}
            # Read only the non-secret URL under the dedicated user; never emit binding JSON.
            compare = "import json,sys;print(json.load(open(sys.argv[1]))['controller_url']==sys.argv[2])"
            rc, raw, _ = command(["sudo", "-n", "-u", self.user, "--", "python3", "-I", "-c",
                                    compare, str(P(self.state)/f"binding-{alias}.json"), url])
            if rc or raw.strip() != b"True":
                return "BLOCKED", "Existing alias URL mismatch or unverified; no replacement attempted", {}
            if row.get("registration") != "enrolled" or row.get("credential_state") != "refresh_not_expired" or row.get("configured_capacity") != capacity:
                return "BLOCKED", "Existing alias registration or capacity differs; policy preserved", {}
            return "PASS", "Existing matching alias preserved", {"configured_capacity": capacity}
        if not self.status or not url:
            return "BLOCKED", "Runner status or expected controller URL unavailable", {}
        if not self.approve(f"Register new alias {alias} at configured controller using one-use token"):
            return "PENDING_MANUAL", "Create an enrollment token; registration requires approval", {}
        token = getpass.getpass("One-use enrollment token (hidden): ")
        if not token:
            return "BLOCKED", "Enrollment token missing", {}
        rc, _, ev = self.ar("register", "--state", self.state, "--alias", alias, "--url", url,
                            "--capacity", str(capacity), data=(token+"\n").encode())
        del token
        if rc:
            return "FAIL", "Registration failed; obtain fresh token if needed", ev
        self.observe()
        if self.row(alias).get("registration") != "enrolled":
            return "BLOCKED", "Enrollment response not reflected in Runner state", ev
        return "PASS", "New alias registered; no extra grants applied", ev

    def heartbeat(self, i):
        alias, _, _, capacity, _ = self.aliases[i]
        deadline = time.monotonic() + self.args.wait
        while True:
            self.observe()
            result = capacity_verdict(self.row(alias), capacity, int(time.time()))
            if result[0] == "PASS" or time.monotonic() >= deadline:
                break
            time.sleep(min(5, max(0, deadline-time.monotonic())))
        return result

    def overlap(self):
        deadline = time.monotonic() + self.args.wait
        samples = []
        while True:
            self.observe()
            rows = [self.row(a[0]) for a in self.aliases]
            if self.status.get("daemon_running") is True and all(type(r.get("executing")) is int for r in rows):
                sample = {"at": int(time.time()), "executing": [r["executing"] for r in rows],
                          "claimed": [r.get("claimed") for r in rows]}
                samples.append(sample)
                if sample["executing"] == [a[3] for a in self.aliases]:
                    return "PASS", "One daemon reports both aliases executing at configured capacity", {"samples": samples}
            if time.monotonic() >= deadline:
                if any(all(n > 0 for n in s["executing"]) for s in samples):
                    return "PASS", "One daemon reports contemporaneous execution in both aliases", {"samples": samples}
                return "PENDING_MANUAL", "No overlap observed; while approved test workloads are executing rerun the script", {"samples": samples}
            time.sleep(min(2, max(0, deadline-time.monotonic())))

    def independent(self):
        self.observe()
        rows = [self.row(a[0]) for a in self.aliases]
        results = [capacity_verdict(r, a[3], int(time.time())) for r, a in zip(rows, self.aliases)]
        ev = {"aliases": [x[2] for x in results], "actual_overlap_verified": False}
        if any(x[0] != "PASS" for x in results):
            return "BLOCKED", "Both aliases must report independent usable capacity", ev
        # A single contemporaneous executing sample proves both pools can
        # execute, not that every configured slot can execute concurrently.
        overlap = self.report["steps"].get("18", {})
        if overlap.get("status") == "PASS":
            maximum = [max(sample["executing"][i] for sample in overlap["evidence"]["samples"]) for i in range(2)]
            ev["maximum_observed_execution"] = maximum
            ev["actual_overlap_verified"] = True
            if any(sample["executing"] == [a[3] for a in self.aliases] for sample in overlap["evidence"]["samples"]):
                return "PASS", "Both independent alias capacities actually executing concurrently", ev
        return "PENDING_MANUAL", "Configured/effective/advertised capacity verified; full independent capacity has not been observed executing", ev

    def external(self, n):
        # A verifier is explicitly operator-supplied. Default to attended
        # operation. A previous successful non-read-only verifier is never
        # rerun automatically (it may have caused a billable side effect).
        prior = self.previous.get("steps", {}).get(str(n), {})
        if self.args.verifier and prior.get("status") == "PASS" and not self.args.verifier_read_only:
            return "PENDING_MANUAL", "Previous verifier PASS retained as historical evidence; use a read-only verifier to revalidate without replay", {"prior_evidence_sha256": digest(json.dumps(prior.get("evidence", {}), sort_keys=True).encode())}
        if self.args.verifier and (self.args.verifier_read_only or self.approve(
                f"Execute operator-reviewed verifier for step {n} (may access controller or spend quota)")):
            path = P(self.args.verifier)
            if not path.is_file():
                return "BLOCKED", "Operator verifier not found", {}
            fingerprint = file_hash(path)
            rc, raw, ev = command([self.args.verifier, str(n)], timeout=self.args.verifier_timeout)
            val = read_json(raw)
            status = val.get("status")
            # Only bounded typed counters/booleans are copied. Opaque text
            # (including identifiers and possible credentials) is hashed.
            observations = val.get("observations")
            safe = {}
            if isinstance(observations, dict) and len(observations) <= 64:
                for k, v in observations.items():
                    if not isinstance(k, str) or not re.fullmatch(r"[a-z][a-z0-9_]{0,63}", k):
                        continue
                    if type(v) in (int, bool) and (type(v) is bool or 0 <= v <= 10**12):
                        safe[k] = v
                    elif isinstance(v, str) and 0 < len(v) <= 1024:
                        safe[k + "_sha256"] = digest(v.encode())
            if rc == 0 and status == "PASS" and val.get("evidence_verified") is True and safe:
                return "PASS", "Operator-supplied verifier reported verified evidence", dict(
                    ev, evidence_kind="operator_verifier", verifier_sha256=fingerprint, observations=safe)
            if rc != 0:
                return "FAIL", "Controller verifier failed; inspect its private output locally", ev
            # Keep the concrete manual procedure even if the verifier cannot
            # establish the evidence.
        reasons = {
            10: "Start the normal controller A workload once in its UI, recording exact job ID; approval required for billable work.",
            11: "Verify emitted artifact content/checksums, provenance and accepted receipt for that same job.",
            15: "Verify controller B's authorized provider, agent and granted tools/skills, without expanding grants.",
            16: "Create and confirm the objective through the normal human approval workflow.",
            17: "Verify exact work/run lineage, actual artifact and authorized handoff.",
            18: "Run two independent approved test workloads, collect correlated execution intervals proving overlap (not claim overlap).",
            21: "Run approved disposable cancellation, timeout, retry and recovery cases; never cancel production work.",
            22: "Use a disposable test registration, explicitly revoke/re-register it while the other alias stays healthy.",
            23: "On a disposable host, drain then explicitly restart, verifying same registrations and durable receipts; no automatic production restart.",
        }
        return "PENDING_MANUAL", reasons[n], {}

    def run(self):
        selected = set(STEPS)
        if self.args.scope == "runner":
            selected -= A_STEPS | B_STEPS | CROSS
        elif self.args.scope == "controller-a":
            selected -= B_STEPS | CROSS
        elif self.args.scope == "controller-b":
            selected -= A_STEPS | CROSS
        methods = {1:self.host, 2:self.build_runner, 3:self.installation, 4:self.doctor, 5:self.daemon,
                   6:lambda:self.deployment(0), 7:lambda:self.registration(0), 8:lambda:self.heartbeat(0),
                   9:lambda:self.doctor(True), 12:lambda:self.deployment(1), 13:lambda:self.registration(1),
                   14:lambda:self.heartbeat(1), 18:self.overlap, 19:self.independent}
        deps = {2:[1], 3:[1,2], 4:[3], 5:[3], 7:[5], 8:[7], 9:[4],
                10:[8,9], 11:[10], 13:[5], 14:[13], 15:[14], 16:[15],
                17:[16], 18:[8,14], 19:[8,14], 20:[4], 21:[20], 22:[8,14], 23:[5]}
        # Step 20 uses Doctor's actual host-marker canary; additional real
        # sandbox tests are handled by the existing acceptance.py runner below.
        methods[20] = self.boundary
        for n in range(1, 24):
            if n not in selected:
                self.record(n, "SKIPPED", "Outside selected scope")
                continue
            if any(self.report["steps"].get(str(d), {}).get("status") != "PASS" for d in deps.get(n, [])):
                self.record(n, "BLOCKED", "Prerequisite step not PASS; resolve first")
                continue
            try:
                result = methods[n]() if n in methods else self.external(n)
            except (OSError, ValueError, subprocess.SubprocessError):
                result = ("FAIL", "Local operation failed; raw diagnostic omitted to protect credentials", {})
            self.record(n, *result)
        verdict = all(self.report["steps"][str(n)]["status"] == "PASS" for n in selected if n != 24)
        self.report["verdict"] = "GO" if verdict else "NO-GO"
        self.report["resume"] = {"report": str(self.path), "first_incomplete_step":
            next((n for n in sorted(selected-{24}) if self.report["steps"][str(n)]["status"] != "PASS"), None)}
        self.record(24, "PASS" if verdict else "BLOCKED", self.report["verdict"])
        self.say(f"Report: {self.path}\nLog: {self.log_path}\nRepeat the same options with --resume {self.path}")
        return 0 if verdict else 2

    def boundary(self):
        if self.args.managed_tests and self.args.managed_tests_sha256:
            test = P(self.args.managed_tests).absolute()
            if not test.is_file() or file_hash(test) != self.args.managed_tests_sha256:
                return "BLOCKED", "Managed test executable digest mismatch", {}
            if not self.approve("Run real disposable managed namespace and workspace tests"):
                return "PENDING_MANUAL", "Real sandbox tests require explicit approval", {}
            return self.run_boundary_tests(test, self.args.managed_tests_sha256)
        checkout = self.git_source(self.args.source_dir)
        if not self.source or checkout != {"checkout_commit": self.source, "clean": True, "deployment_verified": False}:
            return "PENDING_MANUAL", "Doctor host marker passed; provide exact reviewed checkout or approved managed test executable for real isolation acceptance", {}
        if not self.approve("Build reviewed managed Linux test binary and run disposable real isolation tests"):
            return "PENDING_MANUAL", "Real sandbox tests require explicit approval", {}
        try:
            proc = subprocess.run(["cargo", "test", "--locked", "--lib", "--no-run", "--message-format=json"],
                                  cwd=self.args.source_dir, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=3600)
            if proc.returncode:
                return "FAIL", "Managed test build failed", {"stderr_sha256":digest(proc.stderr)}
            executables = []
            for line in proc.stdout.splitlines():
                val = read_json(line)
                if val.get("reason") == "compiler-artifact" and val.get("executable") and val.get("profile", {}).get("test"):
                    executables.append(P(val["executable"]))
            if len(executables) != 1 or not executables[0].is_file():
                return "BLOCKED", "Exact test executable could not be identified", {}
            artifact = executables[0]
            with tempfile.TemporaryDirectory(prefix="runner-acceptance-", dir="/var/tmp") as tmp:
                folder = P(tmp)
                folder.chmod(0o755)
                test = folder / "managed-runtime-tests"
                shutil.copyfile(artifact, test)
                test.chmod(0o755)
                return self.run_boundary_tests(test, file_hash(artifact))
        except (OSError, subprocess.TimeoutExpired):
            return "FAIL", "Managed test build or staging failed", {}

    def run_boundary_tests(self, test, expected):
        cases = ("managed_jail::tests::real_nsjail_workspace_and_host_boundary",
                 "managed_network::tests::real_offline_namespaces_are_distinct")
        results = []
        for case in cases:
            rc, raw, ev = command(["sudo", "-n", "-u", self.user, "--", str(test), "--ignored", "--exact", case], timeout=180)
            passed = rc == 0 and b"1 passed; 0 failed; 0 ignored" in raw
            results.append(dict(ev, case=case, passed=passed))
        evidence = {"cases": results, "test_sha256":expected}
        return ("PASS", "Real managed namespace and workspace checks passed", evidence) if all(x["passed"] for x in results) else ("FAIL", "Real managed tests failed; review local prerequisites", evidence)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--scope", choices=("runner", "controller-a", "controller-b", "full"), default="full")
    parser.add_argument("--check-only", action="store_true")
    parser.add_argument("--apply", action="store_true", help="prompt before any installation, login, registration or live call")
    parser.add_argument("--output", default="runner-acceptance")
    parser.add_argument("--resume", help="previous private report; recheck actual state rather than trusting previous PASS")
    parser.add_argument("--source-dir")
    parser.add_argument("--source", help="reviewed full Runner commit")
    parser.add_argument("--binary", default="/usr/local/bin/ap-runner")
    parser.add_argument("--state", default="/var/lib/ap-runner")
    parser.add_argument("--profile")
    parser.add_argument("--driver", choices=("codex", "claude", "agy"))
    parser.add_argument("--model")
    parser.add_argument("--online", action="store_true", help="verify configured public network route with Doctor")
    parser.add_argument("--wait", type=int, default=60)
    parser.add_argument("--verifier", help="absolute path to an operator-reviewed executable for controller-owned acceptance")
    parser.add_argument("--verifier-read-only", action="store_true", help="operator declares verifier is a read-only evidence check; safe to revalidate on resume")
    parser.add_argument("--verifier-timeout", type=int, default=900)
    parser.add_argument("--managed-tests")
    parser.add_argument("--managed-tests-sha256")
    for suffix, capacity in (("a", 4), ("b", 2)):
        parser.add_argument("--alias-"+suffix, default="controller-"+suffix)
        parser.add_argument("--url-"+suffix)
        parser.add_argument("--health-"+suffix)
        parser.add_argument("--capacity-"+suffix, default=capacity, type=int)
        parser.add_argument("--source-"+suffix, help="controller checkout directory; does not prove deployed SHA")
    args = parser.parse_args()
    if args.apply and args.check_only:
        parser.error("--apply and --check-only are mutually exclusive")
    if args.source and not SHA.fullmatch(args.source):
        parser.error("--source needs a full reviewed commit SHA")
    if args.profile and not SAFE.fullmatch(args.profile):
        parser.error("Invalid profile")
    if args.alias_a == args.alias_b or not all(SAFE.fullmatch(s) for s in (args.alias_a, args.alias_b)):
        parser.error("Two distinct safe aliases required")
    if not all(1 <= c <= 256 for c in (args.capacity_a, args.capacity_b)) or not 0 <= args.wait <= 180 or not 30 <= args.verifier_timeout <= 3600:
        parser.error("Invalid capacity or timeout")
    if args.verifier_read_only and not args.verifier:
        parser.error("--verifier-read-only requires --verifier")
    if args.verifier and not P(args.verifier).is_absolute():
        parser.error("Verifier path must be absolute")
    try:
        for key in ("url_a", "url_b", "health_a", "health_b"):
            setattr(args, key, clean_url(getattr(args, key)))
        for url in (args.url_a, args.url_b):
            if url and not urllib.parse.urlsplit(url).path.endswith("/runner/v1/"):
                parser.error("Controller registration URL must end in /runner/v1/")
        os.umask(0o077)
        return Run(args).run()
    except (ValueError, OSError):
        print("Acceptance initialization failed: check private report directory, parameters and permissions.", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
