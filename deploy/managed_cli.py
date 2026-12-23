#!/usr/bin/env python3
"""Compatibility entry point for the Runner's managed CLI auth lifecycle.

Vendor installation and updates are always operator actions. This wrapper no
longer authenticates a second host session: it uses the same managed profile
and subscription lock as the Runner's jobs.
"""
import argparse
import json
import os
from pathlib import Path
import pwd
import re
import stat
import subprocess
import sys

RUNNER_HOME = Path("/var/lib/ap-runner")
PROFILE_ROOT = Path("/opt/ap-runner/managed-runtime/providers")
VENDOR_DOCS = {
    "codex": "https://developers.openai.com/codex/cli/",
    "agy": "https://antigravity.google/docs/cli/",
    "claude": "https://code.claude.com/docs/en/setup",
}


def validate_profile(profile):
    if not re.fullmatch(r"[a-z0-9][a-z0-9_-]{0,63}", profile):
        raise ValueError("invalid managed profile name")
    return profile


def command(provider, action, profile, state, binary):
    if action not in ("login", "logout", "status"):
        raise ValueError(f"Manage this CLI with the official vendor instructions at {VENDOR_DOCS[provider]}")
    return [str(binary), "cli-auth", "--state", str(state), "--profile", validate_profile(profile),
            "--driver", provider, "--action", action]


def validate_account(account, uid, gid, groups):
    if uid == 0 or gid == 0 or uid != account.pw_uid or gid != account.pw_gid or set(groups) - {gid}:
        raise ValueError("run as the dedicated ap-runner service identity without supplementary groups")


def clean_env():
    return {"HOME": str(RUNNER_HOME), "USER": "ap-runner", "LOGNAME": "ap-runner",
            "PATH": "/usr/bin:/bin", "LANG": "C.UTF-8",
            "TERM": "xterm-256color" if sys.stdout.isatty() else "dumb"}


def trusted_file(path, *, executable=False):
    resolved = path.resolve(strict=True)
    info = resolved.stat()
    if not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o6022:
        raise ValueError("managed Runner executable or manifest is untrusted")
    if executable and not info.st_mode & 0o111:
        raise ValueError("managed Runner is not executable")
    for parent in resolved.parents:
        info = parent.stat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
            raise ValueError("managed Runner installation path is untrusted")
    return resolved


def runner_executable(explicit):
    if explicit:
        if not explicit.is_absolute():
            raise ValueError("use an absolute installed Runner path")
        return trusted_file(explicit, executable=True)
    for path in (Path("/opt/ap-runner/current/ap-runner"), Path("/usr/local/bin/ap-runner")):
        if path.exists():
            return trusted_file(path, executable=True)
    raise ValueError("install the reviewed native Runner binary before managing CLI authentication")


def staged_version(profile, provider):
    path = PROFILE_ROOT / validate_profile(profile) / "profile.json"
    manifest = trusted_file(path)
    if manifest != path:
        raise ValueError("managed CLI manifest must not be a symlink")
    with manifest.open("rb") as source:
        metadata = json.loads(source.read(65536))
    if not isinstance(metadata, dict) or metadata.get("driver") != provider or not isinstance(metadata.get("version"), str):
        raise ValueError("managed CLI manifest has no staged provider version")
    return metadata["version"]


def manage(args):
    validate_account(pwd.getpwnam("ap-runner"), os.geteuid(), os.getegid(), os.getgroups())
    profile = validate_profile(args.profile or args.provider)
    if args.action == "version":
        print(f"Staged version: {staged_version(profile, args.provider)}; run Doctor to verify executable compatibility.")
        return
    if args.action == "login" and not (sys.stdin.isatty() and sys.stdout.isatty()):
        raise ValueError("login must run in the operator's private interactive terminal")
    binary = runner_executable(args.runner)
    subprocess.run(command(args.provider, args.action, profile, args.state, binary),
                   cwd=str(RUNNER_HOME), env=clean_env(), check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("provider", choices=VENDOR_DOCS)
    parser.add_argument("action", choices=["login", "logout", "status", "version"])
    parser.add_argument("--state", default=str(RUNNER_HOME))
    parser.add_argument("--profile")
    parser.add_argument("--runner", type=Path)
    args = parser.parse_args()
    try:
        manage(args)
    except KeyError:
        print("Provision the dedicated Runner account with managed setup first.", file=sys.stderr)
        return 2
    except subprocess.CalledProcessError as exc:
        return exc.returncode or 1
    except ValueError as exc:
        print(str(exc), file=sys.stderr)
        return 2
    except OSError:
        print("Cannot access the managed Runner installation or profile.", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
