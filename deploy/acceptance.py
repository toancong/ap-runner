#!/usr/bin/env python3
"""Run named existing checks and emit evidence; never deploy or spend quota by default."""
import argparse
import hashlib
import json
import os
import platform
import re
import signal
import subprocess
import sys
import time
from pathlib import Path

LIB = {
    "security.workspace": "managed_jail::tests::real_nsjail_workspace_and_host_boundary",
    "security.network-offline": "managed_network::tests::real_offline_namespaces_are_distinct",
    "security.network-public": "managed_network::tests::real_public_web_and_cleanup",
    "security.network-proxy": "managed_network::tests::real_proxy_egress_enforcement",
    "reliability.deadline": "managed_jail::lifecycle_runtime::real_managed_deadline_stops_descendants",
    "reliability.cancel": "managed_jail::lifecycle_runtime::real_managed_lease_stop_cancels_descendants",
    "reliability.kernel-deadline": "managed_jail::lifecycle_runtime::real_managed_shell_failure_and_kernel_deadline",
    "reliability.crash": "managed_jail::lifecycle_runtime::real_managed_runner_crash_recovery",
    "reliability.workspace-quota": "managed_jail::lifecycle_runtime::real_managed_workspace_quota_stops_descendants",
    "reliability.disk-full": "state::real_full_state_filesystem_preserves_previous_record",
    "security.delegated-cgroup": "managed_jail::lifecycle_runtime::real_managed_aggregate_cgroup_limits_are_applied",
}
LOCAL_PROVIDER = {
    "provider.codex-local": "real_codex_native_sandbox",
    "provider.claude-local": "real_claude_local_readiness",
    "provider.agy-local": "real_agy_local_readiness",
}
LIVE = {
    "provider.codex-live": "live_codex_subscription",
    "provider.claude-live": "live_claude_subscription",
    "provider.agy-live": "live_agy_subscription",
    "provider.api-controller": "live_api_controller_job",
    "provider.api-remote-tool": "live_remote_api_tool",
    "provider.native-mcp": "live_native_cli_mcp",
    "security.approval-pause": "live_remote_tool_approval_pause",
    "provider.artifact": "live_remote_artifact_receipt",
    "multi-controller.live-overlap": "live_concurrent_controller_jobs",
}
AUTOMATED = {
    "implementation.rust": ["cargo","test","--locked","--all-targets"],
    "implementation.wire": ["python3","-m","unittest","discover","-s","tests","-p","test_*.py"],
    "implementation.deployment": ["python3","-m","unittest","discover","-s","deploy","-p","test_*.py"],
}
MANUAL = {
    "deployment.install-setup": "Approved release prepare, setup, install and systemd status",
    "deployment.register-reregister": "Register two isolated staging aliases and rotate one registration",
    "deployment.upgrade-rollback": "Use native updater against approved, state-compatible releases",
    "deployment.reboot": "Explicit staging reboot after enabling unit, then inspect same registrations",
    "multi-controller.recovery": "Revoke one staging alias in flight; verify the other continues",
    "security.controller-action-ledger": "Verify actual grant revocation, approval and artifact authorization on controller",
}
ALL = list(AUTOMATED) + list(LIB) + list(LOCAL_PROVIDER) + list(LIVE) + list(MANUAL)
PASS_LINE = re.compile(r"test result: ok\. (\d+) passed; 0 failed; (\d+) ignored")


def sha(path):
    with Path(path).open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def evidence_result(command, cwd, environment, timeout, exact):
    started = time.monotonic()
    try:
        process=subprocess.Popen(command,cwd=cwd,env=environment,stdin=subprocess.DEVNULL,
                                 stdout=subprocess.PIPE,stderr=subprocess.PIPE,start_new_session=True)
        try:
            stdout,stderr=process.communicate(timeout=timeout)
        except subprocess.TimeoutExpired:
            # A named acceptance case owns this group. Never leave a local
            # worker running after reporting a timeout or retry the execution.
            try: os.killpg(process.pid,signal.SIGKILL)
            except ProcessLookupError: pass
            process.communicate()
            return {"status":"FAIL","reason":"execution deadline exceeded"}
        output=subprocess.CompletedProcess(command,process.returncode,stdout,stderr)
    except OSError:
        return {"status":"BLOCKED","reason":"test executable unavailable"}
    # Raw provider diagnostics and fixture inputs are never included.
    text = output.stdout.decode("utf-8",errors="replace")
    matches = [(int(p),int(i)) for p,i in PASS_LINE.findall(text)]
    passed = output.returncode == 0
    if exact:
        passed = passed and (1,0) in matches
    elif command[:2] == ["cargo","test"]:
        passed = passed and any(p>0 for p,_ in matches)
    elif "unittest" in command:
        match=re.search(r"Ran (\d+) tests?",output.stderr.decode("utf-8",errors="replace"))
        passed=passed and bool(match and int(match.group(1))>0)
    return {"status":"PASS" if passed else "FAIL","exit_code":output.returncode,
            "duration_seconds":round(time.monotonic()-started,3),
            "stdout_sha256":hashlib.sha256(output.stdout).hexdigest(),
            "stderr_sha256":hashlib.sha256(output.stderr).hexdigest(),
            "rust_results":[{"passed":p,"ignored":i} for p,i in matches]}


def source_verified(root,source):
    if root is None:return False
    try:
        head=subprocess.check_output(["git","-C",str(root),"rev-parse","HEAD"],text=True).strip()
        dirty=subprocess.check_output(["git","-C",str(root),"status","--porcelain","--untracked-files=no"],text=True)
        return head==source and not dirty.strip()
    except (OSError,subprocess.SubprocessError):
        return False


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source",required=True,help="full reviewed source SHA")
    parser.add_argument("--source-dir",type=Path,help="clean exact checkout for implementation tests")
    parser.add_argument("--runner",type=Path,help="approved installed executable")
    parser.add_argument("--state",default="/var/lib/ap-runner")
    parser.add_argument("--managed-tests",type=Path)
    parser.add_argument("--managed-tests-sha256")
    parser.add_argument("--provider-tests",type=Path)
    parser.add_argument("--provider-tests-sha256")
    parser.add_argument("--case",choices=ALL,action="append",default=[])
    parser.add_argument("--live",action="store_true",help="explicitly authorize selected billable provider tests")
    parser.add_argument("--timeout",type=int,default=900)
    parser.add_argument("--output",type=Path,required=True)
    args=parser.parse_args()
    if not re.fullmatch("[0-9a-f]{40}",args.source) or not 30<=args.timeout<=3600:
        parser.error("use exact source SHA and bounded timeout")
    chosen=set(args.case or (AUTOMATED if args.source_dir else ()))
    if chosen.intersection(LIVE) and not args.live:
        parser.error("live provider cases require --live")
    os.umask(0o077)
    exact_checkout=source_verified(args.source_dir,args.source)
    environment=os.environ.copy()
    runner_metadata=None
    if args.runner and args.runner.is_file():
        runner_metadata={"sha256":sha(args.runner),"version":None,"build_commit":None}
        environment["RUNNER_ACCEPTANCE_BINARY"]=str(args.runner.resolve())
        environment["RUNNER_ACCEPTANCE_STATE"]=args.state
        try:
            status=subprocess.run([str(args.runner.resolve()),"status","--json","--state",args.state],
                                  stdin=subprocess.DEVNULL,stdout=subprocess.PIPE,stderr=subprocess.PIPE,timeout=15,check=True)
            data=json.loads(status.stdout)
            runner_metadata.update(version=data.get("runner_version"),build_commit=data.get("build_commit"))
        except (OSError,ValueError,subprocess.SubprocessError):
            pass
    results={}
    for case in ALL:
        if case in MANUAL:
            results[case]={"status":"NOT RUN","reason":"explicit operator acceptance required","procedure":MANUAL[case]}
            continue
        kind="controlled implementation" if case in AUTOMATED else "live provider/controller" if case in LIVE else "real Linux/local provider"
        record={"type":kind,"status":"NOT RUN"}
        if case in chosen:
            if case in AUTOMATED:
                if not exact_checkout:record.update(status="BLOCKED",reason="clean exact source checkout unavailable")
                else:record.update(evidence_result(AUTOMATED[case],args.source_dir,environment,args.timeout,False),source_verified=True)
            else:
                binary,expected,test=(args.managed_tests,args.managed_tests_sha256,LIB[case]) if case in LIB else (
                    args.provider_tests,args.provider_tests_sha256,(LOCAL_PROVIDER|LIVE)[case])
                if not binary or not binary.is_file() or not expected or sha(binary)!=expected:
                    record.update(status="BLOCKED",reason="approved exact test executable and digest required")
                elif case in LOCAL_PROVIDER|LIVE and not (runner_metadata and runner_metadata["build_commit"]==args.source):
                    record.update(status="BLOCKED",reason="approved Runner build source must match")
                else:
                    record.update(evidence_result([str(binary.resolve()),"--ignored","--exact",test],None,environment,args.timeout,True),
                                  executable_sha256=expected,test_digest_verified=True,source_verified=False,
                                  runner_build_commit_matches=bool(runner_metadata and runner_metadata["build_commit"]==args.source))
        results[case]=record
    providers={}
    base=Path("/opt/ap-runner/managed-runtime/providers")
    if base.is_dir():
        for path in base.glob("*/profile.json"):
            try:
                if path.is_symlink() or path.stat().st_uid!=0 or path.stat().st_size>65536:continue
                p=json.loads(path.read_text())
                if isinstance(p.get("version"),str) and len(p["version"])<=256:
                    providers[path.parent.name]={"configured_version":p["version"],"driver":p.get("driver")}
            except (OSError,ValueError,AttributeError):pass
    report={"source_commit":args.source,"exact_checkout":exact_checkout,"runner":runner_metadata,
            "environment":{"system":platform.system(),"machine":platform.machine(),"kernel":platform.release()},
            "provider_versions":providers,"created_epoch":int(time.time()),"cases":results,
            "note":"Controlled implementation PASS is not live runtime acceptance. Manual/unselected checks remain NOT RUN."}
    with args.output.open("x") as out:json.dump(report,out,indent=2);out.write("\n")
    if any(row["status"] in ("FAIL","BLOCKED") for row in results.values()):
        return 1
    return 0

if __name__=="__main__":sys.exit(main())
