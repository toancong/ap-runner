#!/usr/bin/env python3
"""Operator-only session management for manually installed vendor CLIs."""

import argparse
import fcntl
import os
from pathlib import Path
import pwd
import stat
import subprocess
import sys

CLI_USER = "ap-runner-cli"
CLI_HOME = Path("/var/lib/ap-runner-cli")
VENDOR_DOCS = {
    "codex": "https://developers.openai.com/codex/cli/",
    "agy": "https://antigravity.google/docs/cli/",
    "claude": "https://code.claude.com/docs/en/setup",
}
VENDOR_AUTH = {
    "codex": {"login": ["login", "--device-auth"], "logout": ["logout"], "status": ["login", "status"]},
    "agy": {"login": ["login", "--no-browser"], "logout": ["logout"], "status": ["login", "--status"]},
    "claude": {"login": ["auth", "login"], "logout": ["auth", "logout"], "status": ["auth", "status"]},
}


def command(provider, action, home):
    binary = str(home / ".local/bin" / provider)
    if action == "version":
        return [binary, "--version"]
    if action in VENDOR_AUTH[provider]:
        return [binary, *VENDOR_AUTH[provider][action]]
    raise ValueError(f"Manage the CLI with the official vendor instructions at {VENDOR_DOCS[provider]}")


def validate_account(account, runner, uid, gid, groups):
    if (
        uid == 0 or gid == 0 or uid != account.pw_uid or gid != account.pw_gid
        or uid == runner.pw_uid or gid == runner.pw_gid or set(groups) - {gid}
        or Path(account.pw_dir) != CLI_HOME
    ):
        raise ValueError("run as the separate ap-runner-cli service account without supplementary groups")
    return CLI_HOME


def verify_private_dir(path, uid):
    metadata = path.lstat()
    if not stat.S_ISDIR(metadata.st_mode) or metadata.st_uid != uid or metadata.st_mode & 0o077:
        raise ValueError("the dedicated CLI home and profile directory must be real private directories owned by ap-runner-cli")


def clean_env(home):
    # Never forward inherited provider keys, agent config, proxy, or the operator's keyring.
    return {
        "HOME": str(home),
        "USER": CLI_USER,
        "LOGNAME": CLI_USER,
        "PATH": "/usr/bin:/bin",
        "TERM": "xterm-256color" if sys.stdout.isatty() else "dumb",
        "LANG": "C.UTF-8",
        "NPM_CONFIG_USERCONFIG": "/dev/null",
        "NPM_CONFIG_GLOBALCONFIG": "/dev/null",
        "DISABLE_AUTOUPDATER": "1",
    }


def agy_bus(uid):
    runtime = Path("/run/user") / str(uid)
    bus = runtime / "bus"
    try:
        verify_private_dir(runtime, uid)
        metadata = bus.lstat()
        if not stat.S_ISSOCK(metadata.st_mode) or metadata.st_uid != uid:
            raise ValueError("incorrect D-Bus socket")
    except (OSError, ValueError):
        raise ValueError(
            "AGY authentication needs an active, dedicated ap-runner-cli D-Bus session and unlocked keyring; "
            "do not forward your personal keyring"
        ) from None
    return {"XDG_RUNTIME_DIR": str(runtime), "DBUS_SESSION_BUS_ADDRESS": f"unix:path={bus}"}


def run_command(args, home, env):
    path = Path(args[0])
    if path.is_relative_to(home):
        try:
            resolved = path.resolve(strict=True)
            if not resolved.is_relative_to(home) or not resolved.is_file() or not os.access(resolved, os.X_OK):
                raise ValueError("unusable local provider executable")
        except (OSError, RuntimeError, ValueError):
            raise ValueError("provider executable missing or outside the dedicated profile: follow the official vendor installation instructions") from None
    elif not path.is_file():
        raise ValueError(f"missing system prerequisite: {path.name}")
    subprocess.run(args, cwd=home, env=env, check=True)


def manage(args):
    uid = os.geteuid()
    root = validate_account(pwd.getpwnam(CLI_USER), pwd.getpwnam("ap-runner"), uid, os.getegid(), os.getgroups())
    if args.action == "login" and not (sys.stdin.isatty() and sys.stdout.isatty()):
        raise ValueError("login must run in the operator's private interactive terminal")
    os.umask(0o077)
    verify_private_dir(root, uid)
    home = root / args.provider
    home.mkdir(mode=0o700, exist_ok=True)
    verify_private_dir(home, uid)
    for directory in (home / ".local", home / ".local/bin"):
        directory.mkdir(mode=0o700, exist_ok=True)
        verify_private_dir(directory, uid)
    env = clean_env(home)
    if args.provider == "agy" and args.action in VENDOR_AUTH["agy"]:
        env.update(agy_bus(uid))

    fd = os.open(home / ".runner-cli.lock", os.O_CREAT | os.O_NOFOLLOW | os.O_RDWR | os.O_CLOEXEC, 0o600)
    with os.fdopen(fd, "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        run_command(command(args.provider, args.action, home), home, env)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("provider", choices=VENDOR_AUTH)
    parser.add_argument("action", choices=["login", "logout", "status", "version"])
    args = parser.parse_args()
    try:
        manage(args)
    except KeyError:
        print("Provision the dedicated Runner accounts with the managed setup first.", file=sys.stderr)
        return 2
    except subprocess.CalledProcessError as exc:
        print(f"Vendor command failed (exit {exc.returncode}); see its terminal output.", file=sys.stderr)
        return 1
    except BlockingIOError:
        print("Another lifecycle command is already active for this provider.", file=sys.stderr)
        return 1
    except ValueError as exc:
        print(str(exc), file=sys.stderr)
        return 2
    except OSError:
        print("Lifecycle operation could not access its local profile or vendor HTTPS endpoint.", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
