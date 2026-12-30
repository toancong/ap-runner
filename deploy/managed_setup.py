#!/usr/bin/env python3
"""Explicit host bootstrap for the default closed managed sandbox on Linux."""

import argparse
import errno
import fcntl
import grp
import hashlib
import json
import os
import platform
import pwd
import re
import shutil
import ssl
import stat
import subprocess
import sys
import tempfile
from contextlib import contextmanager
from pathlib import Path
from typing import NamedTuple
from urllib import request

CONFIG = Path('/etc/ap-runner')
RUNTIME = Path('/opt/ap-runner/managed-runtime')
NSJAIL = Path('/usr/bin/nsjail')
HOST_CA = Path('/etc/ssl/certs/ca-certificates.crt')
# Native service template is embedded so the standalone binary can pipe
# this reviewed script to isolated Python without a source checkout. The
# packaged unit is checked against the default template in regression tests.
SYSTEMD_UNIT = Path('/etc/systemd/system/ap-runner-native.service')
RELEASE_BINARY = Path('/opt/ap-runner/current/ap-runner')
LEGACY_NATIVE_UNIT = b"""[Unit]
Description=Runner managed native execution
Wants=network-online.target
After=network-online.target

[Service]
Type=exec
User=ap-runner
Group=ap-runner
StateDirectory=ap-runner
StateDirectoryMode=0700
UMask=0077
EnvironmentFile=/etc/ap-runner/native.env
ExecStartPre=/opt/ap-runner/current/ap-runner controller-heartbeat --state /var/lib/ap-runner --alias ${RUNNER_ALIAS}
ExecStart=/opt/ap-runner/current/ap-runner controller-json-loop --state /var/lib/ap-runner --alias ${RUNNER_ALIAS} --profile ${RUNNER_PROFILE} --driver ${RUNNER_DRIVER} --model ${RUNNER_MODEL} --continuous --interval-seconds 15
Restart=on-failure
RestartSec=15s
RemainAfterExit=yes
TimeoutStartSec=55s
TimeoutStopSec=3720s
KillMode=mixed
NoNewPrivileges=yes
CapabilityBoundingSet=
TemporaryFileSystem=/tmp:rw,nosuid,nodev,size=1G,mode=1777
TasksMax=512
MemoryMax=6G
ProtectSystem=strict
ReadWritePaths=-/opt/ap-runner/managed-runtime/providers
ProtectHome=yes
StandardOutput=journal
StandardError=journal
"""
NATIVE_UNIT = b"""[Unit]
Description=Runner unified multi-controller daemon
Wants=network-online.target
After=network-online.target

[Service]
Type=exec
User=ap-runner
Group=ap-runner
StateDirectory=ap-runner
StateDirectoryMode=0700
UMask=0077
ExecStart=/opt/ap-runner/current/ap-runner daemon --state /var/lib/ap-runner
Restart=on-failure
RestartSec=15s
RemainAfterExit=yes
TimeoutStartSec=55s
TimeoutStopSec=3720s
KillMode=mixed
NoNewPrivileges=yes
CapabilityBoundingSet=
TemporaryFileSystem=/tmp:rw,nosuid,nodev,size=1G,mode=1777
TasksMax=512
MemoryMax=6G
ProtectSystem=strict
ReadWritePaths=-/opt/ap-runner/managed-runtime/providers
ProtectHome=yes
StandardOutput=journal
StandardError=journal

[Install]
WantedBy=multi-user.target
"""
OFFLINE = b'{"mode":"offline"}\n'
PUBLIC_INTERNET = b'{"mode":"public_internet"}\n'
USERS = ('ap-runner',)
RUNTIME_PACKAGES = ('ca-certificates', 'curl', 'git', 'nodejs', 'npm', 'python3', 'python3-venv',
                    'bubblewrap', 'socat', 'ripgrep', 'dbus', 'gnome-keyring')
PREREQUISITES = ('ca-certificates', 'curl', 'debootstrap', 'iproute2', 'nftables', 'slirp4netns', 'util-linux', 'dbus', 'gnome-keyring')
BUILD_USER = 'ap-runner-build'
BUILD_PACKAGES = ('bison', 'flex', 'g++', 'libnl-route-3-dev', 'libprotobuf-dev',
                  'make', 'pkg-config', 'protobuf-compiler', 'tar')
# NsJail tag 3.6 and its exact Kafel gitlink. Neither archive is executed as root.
UPSTREAM_SOURCE = (
    ('nsjail', 'f78475530b46d0186111a9096b30725f816b55fe',
     'c1e2dc57ff16254d7145935bee4a9148eb47a6b7da1b9e75336cec891be7ab10'),
    ('kafel', '76d0f41bf3eb5c4008713d64b9767b461a9129a3',
     'b9a99b91af7abc84664803709072ee7f6a787dd3f39686484503154d93ef8f33'),
)
SOURCE_LIMIT = 4 * 1024 * 1024
HELPERS = (Path('/usr/bin/ip'), Path('/usr/bin/unshare'), Path('/usr/bin/nsenter'),
           Path('/usr/bin/slirp4netns'), Path('/usr/sbin/nft'))


class Distro(NamedTuple):
    codename: str
    mirror: str
    keyring: str


def profile_name(value):
    if not re.fullmatch(r'[a-z0-9][a-z0-9_-]{0,63}', value):
        raise ValueError('use a lowercase profile name with letters, digits, _ or -')
    return value


def distro(data, arch):
    fields = dict(line.split('=', 1) for line in data.splitlines() if '=' in line)
    os_id = fields.get('ID', '').strip('"')
    version = fields.get('VERSION_CODENAME', '').strip('"')
    if os_id == 'ubuntu' and version == 'noble':
        mirror = {'x86_64': 'https://archive.ubuntu.com/ubuntu',
                  'aarch64': 'https://ports.ubuntu.com/ubuntu-ports'}.get(arch)
        if mirror:
            return Distro(version, mirror, 'ubuntu-archive-keyring')
    if os_id == 'debian' and version in ('bookworm', 'trixie') and arch in ('x86_64', 'aarch64'):
        return Distro(version, 'https://deb.debian.org/debian', 'debian-archive-keyring')
    raise ValueError('automatic setup supports Ubuntu 24.04 and Debian 12/13 on x86_64 or aarch64')


def package_name(value):
    if not re.fullmatch(r'[a-z0-9][a-z0-9+.-]{0,63}', value):
        raise argparse.ArgumentTypeError('use a distro package name')
    return value


def bootstrap_command(distribution, target):
    return ('/usr/bin/unshare', '--mount', '--propagation', 'private', '--',
            '/usr/sbin/debootstrap', '--variant=minbase', '--force-check-gpg',
            f'--keyring=/usr/share/keyrings/{distribution.keyring}.gpg',
            '--components=' + ('main,universe' if distribution.keyring.startswith('ubuntu-') else 'main'),
            distribution.codename, str(target), distribution.mirror)


# Run APT in a separate private mount and PID namespace. No host device
# directory, keyring sockets or host proc is exposed to maintainer scripts.
# The namespace also disappears on abrupt exit; the trap handles normal
# success/failure so the staged root can be safely removed or published.
APT_BOOTSTRAP = r'''
root=$1; shift
proc_mounted=0
dev_mounted=0
cleanup() {
    result=$?
    trap - EXIT HUP INT TERM
    if [ "$dev_mounted" = 1 ]; then umount -R "$root/dev" || result=1; fi
    if [ "$proc_mounted" = 1 ]; then umount "$root/proc" || result=1; fi
    exit "$result"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' HUP TERM
mount -t proc -o nosuid,nodev,noexec proc "$root/proc"
proc_mounted=1
mount -t tmpfs -o nosuid,noexec,mode=0755,size=16M tmpfs "$root/dev"
dev_mounted=1
for device in null zero full random urandom tty; do
    : > "$root/dev/$device"
    mount --bind "/dev/$device" "$root/dev/$device"
done
mkdir "$root/dev/pts"
mkdir -m 1777 "$root/dev/shm"
mount -t devpts -o newinstance,ptmxmode=0666,mode=0620,nosuid,noexec devpts "$root/dev/pts"
ln -s pts/ptmx "$root/dev/ptmx"
ln -s /proc/self/fd "$root/dev/fd"
ln -s /proc/self/fd/0 "$root/dev/stdin"
ln -s /proc/self/fd/1 "$root/dev/stdout"
ln -s /proc/self/fd/2 "$root/dev/stderr"
# minbase may be missing distro CA certificates on an HTTPS mirror. The
# temporary trusted CA bundle is removed before publishing the rootfs.
apt() {
    if [ -f "$root/runner-bootstrap-ca.crt" ]; then
        chroot "$root" /usr/bin/apt-get -o Acquire::https::CaInfo=/runner-bootstrap-ca.crt "$@"
    else
        chroot "$root" /usr/bin/apt-get "$@"
    fi
}
export DEBIAN_FRONTEND=noninteractive
apt -o APT::Update::Error-Mode=any update
apt -o Dpkg::Use-Pty=0 install -y --no-install-recommends -- "$@"
# dpkg --audit can exit zero even when it lists inconsistent packages.
if ! audit=$(chroot "$root" /usr/bin/dpkg --audit); then
    printf '%s\n' "$audit" >&2
    exit 1
fi
if [ -n "$audit" ]; then
    printf 'dpkg --audit: %s\n' "$audit" >&2
    exit 1
fi
apt check
'''.strip()


def apt_bootstrap_command(target, packages=()):
    selected = tuple(dict.fromkeys((*RUNTIME_PACKAGES, *packages)))
    for name in selected:
        package_name(name)
    return ('/usr/bin/unshare', '--mount', '--pid', '--fork', '--kill-child',
            '--propagation', 'private', '--', '/bin/sh', '-eu', '-c',
            APT_BOOTSTRAP, 'runner-bootstrap', str(target), *selected)


def env():
    return {'PATH': '/usr/sbin:/usr/bin:/sbin:/bin', 'LANG': 'C.UTF-8', 'HOME': '/root',
            'DEBIAN_FRONTEND': 'noninteractive'}


def run(argv):
    return subprocess.run(argv, env=env(), check=True, stdin=subprocess.DEVNULL)


def run_logged(argv, path):
    with path.open('wb') as log:
        os.fchmod(log.fileno(), 0o600)
        subprocess.run(argv, env=env(), check=True, stdin=subprocess.DEVNULL,
                       stdout=log, stderr=subprocess.STDOUT)


def preserve_debootstrap_log(staged, logs):
    # debootstrap retains its detailed log at the first path after failure,
    # and normally moves it to /var/log/bootstrap.log on success.
    for source in (staged / 'debootstrap/debootstrap.log', staged / 'var/log/bootstrap.log',
                   logs / 'debootstrap-console.log'):
        if source.is_file() and not source.is_symlink():
            with source.open('rb') as src, (logs / 'debootstrap.log').open('wb') as dst:
                os.fchmod(dst.fileno(), 0o600)
                shutil.copyfileobj(src, dst)
            return
    install_new(logs / 'debootstrap.log', b'debootstrap did not produce a log.\n', 0o600)



def installed(package):
    result = subprocess.run(('/usr/bin/dpkg-query', '-W', '-f=${db:Status-Status}', package),
                            check=False, env=env(), text=True, capture_output=True)
    return result.returncode == 0 and result.stdout == 'installed'


def ensure_packages(distribution, *, needs_build=False):
    keyring_package = 'ubuntu-keyring' if distribution.keyring.startswith('ubuntu-') else distribution.keyring
    packages = (*PREREQUISITES, keyring_package, *(BUILD_PACKAGES if needs_build else ()))
    missing = [p for p in packages if not installed(p)]
    if missing:
        run(('/usr/bin/apt-get', 'update'))
        run(('/usr/bin/apt-get', 'install', '-y', '--no-install-recommends', *missing))


def trusted_dir(path, create=False):
    for entry in reversed((path, *path.parents)):
        if create:
            entry.mkdir(mode=0o755, exist_ok=True)
        info = entry.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
            raise ValueError(f'{entry} must be a root-owned directory not writable by other users')


def trusted_file(path, executable=False):
    trusted_dir(path.parent)
    info = path.lstat()
    if (not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o6022
            or executable and not info.st_mode & 0o111):
        raise ValueError(f'{path} is not a trusted {"executable" if executable else "regular file"}')
    if executable:
        try:
            os.getxattr(path, 'security.capability', follow_symlinks=False)
        except OSError as error:
            if error.errno not in (errno.ENODATA, errno.ENOTSUP):
                raise
        else:
            raise ValueError(f'{path} must not have file capabilities')


def install_new(path, data, mode):
    """Atomic create. Never replace administrator-owned configuration."""
    trusted_dir(path.parent)
    with tempfile.NamedTemporaryFile(dir=path.parent) as tmp:
        os.fchmod(tmp.fileno(), mode)
        tmp.write(data)
        tmp.flush()
        os.fsync(tmp.fileno())
        try:
            os.link(tmp.name, path)
        except FileExistsError:
            pass
    trusted_file(path, executable=bool(mode & 0o111))


def native_unit(binary):
    binary = Path(binary)
    # ExecStart performs systemd specifier/variable expansion; accept only
    # simple absolute paths, not an arbitrary command or shell expression.
    if (not binary.is_absolute() or '..' in binary.parts
            or not re.fullmatch(r'/[A-Za-z0-9_./+-]+', str(binary))):
        raise ValueError('use a simple absolute Runner executable path')
    return NATIVE_UNIT.replace(str(RELEASE_BINARY).encode(), str(binary).encode())


def validate_runner_binary(binary):
    """A service must never start an executable from a mutable user path."""
    binary = Path(binary)
    if binary != RELEASE_BINARY:
        trusted_file(binary, executable=True)
        return
    current = binary.parent
    trusted_dir(current.parent)
    if not os.path.lexists(current):
        # The approved native release updater installs this root-controlled
        # symlink atomically after verification; setup need not activate it.
        return
    if current.is_symlink():
        info = current.lstat()
        if info.st_uid != 0:
            raise ValueError('current release must be selected by root')
        target = current.resolve(strict=True)
        if target.parent != current.parent / 'releases':
            raise ValueError('current release must point into the local release store')
        trusted_file(target / binary.name, executable=True)
    else:
        trusted_file(binary, executable=True)


def require_inactive_legacy_unit():
    result = subprocess.run(('/usr/bin/systemctl', 'show', 'ap-runner-native.service',
                             '--property=ActiveState', '--value'),
                            check=True, env=env(), text=True, capture_output=True)
    if result.stdout.strip() != 'inactive':
        raise ValueError('legacy Runner must be drained and stopped before unit migration; use the drain-first updater')


def install_service(binary):
    if os.geteuid() != 0:
        raise ValueError('service installation must run as root')
    desired = native_unit(binary)
    validate_runner_binary(binary)
    # A second setup operation must not overwrite a concurrently edited unit.
    trusted_dir(CONFIG, create=True)
    lock = CONFIG / '.managed-setup.lock'
    install_new(lock, b'', 0o600)
    with lock.open('rb') as handle:
        fcntl.flock(handle, fcntl.LOCK_EX)
        trusted_dir(SYSTEMD_UNIT.parent)
        if os.path.lexists(SYSTEMD_UNIT):
            trusted_file(SYSTEMD_UNIT)
            current = SYSTEMD_UNIT.read_bytes()
            if current == LEGACY_NATIVE_UNIT:
                require_inactive_legacy_unit()
                update_managed_file(SYSTEMD_UNIT, desired, 0o644)
            elif current != desired:
                raise ValueError('existing operator systemd unit preserved; review it manually')
        else:
            install_new(SYSTEMD_UNIT, desired, 0o644)
            if SYSTEMD_UNIT.read_bytes() != desired:
                raise ValueError('existing operator systemd unit preserved; review it manually')
        run(('/usr/bin/systemctl', 'daemon-reload'))
    print('Native Runner unit installed. No registration, service start or enable was performed.')


def verify_jail_bytes(data, expected):
    if not data.startswith(b'\x7fELF') or len(data) > 64 * 1024 * 1024:
        raise ValueError('NsJail artifact must be a bounded ELF binary')
    if not re.fullmatch(r'[0-9a-f]{64}', expected) or hashlib.sha256(data).hexdigest() != expected:
        raise ValueError('NsJail artifact SHA-256 does not match the administrator-pinned value')


def jail_artifact(path, expected):
    if path is None or expected is None:
        raise ValueError('trusted /usr/bin/nsjail is missing; supply --nsjail-binary and --nsjail-sha256')
    # The source artifact is data, not a command. Open once, no symlinks or specials,
    # read bounded bytes, verify the operator-pinned digest, then install those bytes.
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), 'rb') as src:
        if not stat.S_ISREG(os.fstat(src.fileno()).st_mode):
            raise ValueError('NsJail artifact must be a regular file')
        data = src.read(64 * 1024 * 1024 + 1)
    verify_jail_bytes(data, expected)
    return data


def account(name, create=False):
    home = Path('/var/lib') / name
    try:
        user = pwd.getpwnam(name)
    except KeyError:
        if not create:
            raise ValueError(f'create the dedicated {name} account with managed setup') from None
        run(('/usr/sbin/useradd', '--system', '--user-group', '--no-create-home',
             '--home-dir', str(home), '--shell', '/usr/sbin/nologin', name))
        user = pwd.getpwnam(name)
    group = grp.getgrgid(user.pw_gid)
    if (not user.pw_uid or not user.pw_gid or user.pw_dir != str(home)
            or user.pw_shell not in ('/usr/sbin/nologin', '/sbin/nologin')
            or group.gr_name != name or set(os.getgrouplist(name, user.pw_gid)) != {user.pw_gid}
            or any(member != name for member in group.gr_mem)
            or any((other.pw_gid == user.pw_gid or other.pw_uid == user.pw_uid)
                   and other.pw_name != name for other in pwd.getpwall())):
        raise ValueError(f'{name} must be a dedicated non-interactive account with a private group')
    trusted_dir(home.parent)
    if create:
        try:
            home.mkdir(mode=0o700)
        except FileExistsError:
            pass
        else:
            os.chown(home, user.pw_uid, user.pw_gid, follow_symlinks=False)
    info = home.lstat()
    if (not stat.S_ISDIR(info.st_mode) or info.st_uid != user.pw_uid or info.st_gid != user.pw_gid
            or stat.S_IMODE(info.st_mode) != 0o700):
        raise ValueError(f'{home} must be a non-symlink 0700 directory owned by {name}')
    return user


def jail_policy(uid, gid, *, limits=None):
    # Operator-only numeric limits. Preserve default policy bytes for existing
    # installations; existing customized profiles are never overwritten.
    limits = limits or {}
    allowed = {'cpu_seconds': (1, 21600, 120), 'address_space_mib': (64, 1048576, 8192),
               'file_mib': (1, 16384, 128), 'max_cpus': (0, 256, 0),
               'cgroup_pids': (0, 65536, 0), 'cgroup_memory_mib': (0, 1048576, 0),
               'cgroup_cpu_ms': (0, 256000, 0)}
    if set(limits) - (set(allowed) | {'cgroup_parent'}):
        raise ValueError('unknown jail resource limit')
    selected = {}
    for key, (minimum, maximum, default) in allowed.items():
        value = limits.get(key, default)
        if type(value) is not int or not minimum <= value <= maximum:
            raise ValueError(f'invalid jail resource limit: {key}')
        selected[key] = value
    cpu_count = f"max_cpus: {selected['max_cpus']}\n" if selected['max_cpus'] else ''
    cgroup = ''
    parent = limits.get('cgroup_parent')
    hard_limits = any(selected[key] for key in ('cgroup_pids','cgroup_memory_mib','cgroup_cpu_ms'))
    if parent or hard_limits:
        if not hard_limits or not isinstance(parent, str) or not re.fullmatch(r'/sys/fs/cgroup/(?:[A-Za-z0-9_@.-]+/)*[A-Za-z0-9_@.-]+', parent) or any(part in ('.','..') for part in parent.split('/')):
            raise ValueError('per-attempt cgroup limits require an explicit delegated child under /sys/fs/cgroup')
        # Never mount the hierarchy into the jail or change host delegation.
        # NsJail creates the job cgroup; if delegation is missing, launch fails.
        cgroup = f'use_cgroupv2: true\ncgroupv2_mount: "{parent}"\n'
        for key, field, unit in [('cgroup_pids','cgroup_pids_max',1),('cgroup_memory_mib','cgroup_mem_max',1048576),('cgroup_cpu_ms','cgroup_cpu_ms_per_sec',1)]:
            if selected[key]:
                cgroup += f'{field}: {selected[key]*unit}\n'
    return f'''name: "runner-managed"
mode: ONCE
time_limit: 120
clone_newuser: true
clone_newns: true
clone_newpid: true
clone_newnet: true
clone_newipc: true
clone_newuts: true
keep_caps: false
keep_env: false
mount_proc: true
{cgroup}{cpu_count}rlimit_as: {selected['address_space_mib']}
rlimit_cpu: {selected['cpu_seconds']}
rlimit_core: 0
rlimit_fsize: {selected['file_mib']}
rlimit_nofile: 256
uidmap {{ inside_id: "{uid}" outside_id: "{uid}" count: 1 }}
gidmap {{ inside_id: "{gid}" outside_id: "{gid}" count: 1 }}
mount {{ src: "{RUNTIME / 'rootfs'}" dst: "/" is_bind: true rw: false nosuid: true nodev: true }}
mount {{ dst: "/tmp" fstype: "tmpfs" options: "size=134217728,mode=1777" rw: true nosuid: true nodev: true }}
mount {{ dst: "/runner-home" fstype: "tmpfs" options: "size=134217728,mode=1777" rw: true nosuid: true nodev: true }}
mount {{ src: "/dev/null" dst: "/dev/null" is_bind: true rw: true nosuid: true }}
mount {{ src: "/dev/urandom" dst: "/dev/urandom" is_bind: true rw: false nosuid: true }}
'''.encode()


def rootfs(distribution, create=False, packages=()):
    root = RUNTIME / 'rootfs'
    # Stage under the trusted parent, never mount or copy the real host root.
    # Log outside the disposable stage so a failed setup leaves diagnostics
    # without retaining a partial rootfs or marking it valid.
    if create and not os.path.lexists(root):
        log_parent = RUNTIME / 'bootstrap-logs'
        trusted_dir(log_parent, create=True)
        logs = Path(tempfile.mkdtemp(prefix='attempt-', dir=log_parent))
        install_new(logs / 'apt-install.log', b'APT phase not started.\n', 0o600)
        print(f'Provisioning managed runtime; bootstrap logs: {logs}', flush=True)
        try:
            with tempfile.TemporaryDirectory(prefix='bootstrap-', dir=RUNTIME) as work:
                staged = Path(work) / 'rootfs'
                try:
                    run_logged(bootstrap_command(distribution, staged), logs / 'debootstrap-console.log')
                finally:
                    preserve_debootstrap_log(staged, logs)
                # Prevent service starts during package installation. Fresh
                # base images may already have the same policy; never execute
                # an unknown existing policy under root.
                policy = staged / 'usr/sbin/policy-rc.d'
                deny = b'#!/bin/sh\nexit 101\n'
                install_new(policy, deny, 0o755)
                if policy.read_bytes() != deny:
                    raise ValueError('unexpected service-start policy in fresh runtime')
                temporary_ca = staged / 'runner-bootstrap-ca.crt'
                if (distribution.mirror.startswith('https://')
                        and not (staged / 'etc/ssl/certs/ca-certificates.crt').is_file()):
                    trusted_file(HOST_CA)
                    install_new(temporary_ca, HOST_CA.read_bytes(), 0o644)
                print('Installing managed runtime packages with APT.', flush=True)
                run_logged(apt_bootstrap_command(staged, packages), logs / 'apt-install.log')
                temporary_ca.unlink(missing_ok=True)
                for entry in ('workspace', 'runner-home', 'runner-input', 'runner-output', 'runner-bridge'):
                    (staged / entry).mkdir(mode=0o755)
                # The Runner mounts its executable as a file, not a directory.
                install_new(staged / 'runner-bin', b'', 0o644)
                # Bootstrap tools can copy these from the host; never expose host names or DNS settings.
                for entry, data in (('hostname', b'runner-jail\n'), ('hosts', b'127.0.0.1 localhost\n'),
                                    ('resolv.conf', b'# No direct DNS in managed mode.\n')):
                    target = staged / 'etc' / entry
                    target.unlink(missing_ok=True)
                    install_new(target, data, 0o644)
                install_new(staged / '.runner-managed-image', (distribution.codename + '\n').encode(), 0o644)
                # Validate package state and required files before publishing.
                validate_rootfs(staged, distribution, packages=(*RUNTIME_PACKAGES, *packages))
                staged.rename(root)
        except BaseException:
            print(f'Managed runtime bootstrap failed. Logs: {logs / "debootstrap.log"}; '
                  f'{logs / "apt-install.log"} (console: {logs / "debootstrap-console.log"}). '
                  'No partial rootfs was published. Retry setup after resolving the logged error.',
                  file=sys.stderr, flush=True)
            raise
        else:
            shutil.rmtree(logs)
    validate_rootfs(root, distribution, create=create, packages=packages)


def validate_rootfs(root, distribution, create=False, packages=()):
    trusted_dir(root)
    marker = root / '.runner-managed-image'
    trusted_file(marker)
    if marker.read_text().strip() != distribution.codename:
        raise ValueError('managed root filesystem does not match the installed distribution')
    for entry in ('workspace', 'runner-input', 'runner-output', 'runner-bridge'):
        trusted_dir(root / entry)
    # Earlier managed images predate the ephemeral CLI home mountpoint.
    trusted_dir(root / 'runner-home', create=create)
    trusted_file(root / 'runner-bin')
    trusted_file(root / 'usr/bin/true', executable=True)
    trusted_file(root / 'etc/ssl/certs/ca-certificates.crt')
    if packages:
        status_path = root / 'var/lib/dpkg/status'
        trusted_file(status_path)
        installed_packages = {
            stanza.splitlines()[0].removeprefix('Package: ')
            for stanza in status_path.read_text().split('\n\n')
            if stanza.startswith('Package: ') and 'Status: install ok installed' in stanza.splitlines()
        }
        missing = sorted(set(packages) - installed_packages)
        if missing:
            raise ValueError(f'Existing managed image needs these packages: {", ".join(missing)}. '
                             'Provision them in a new managed image before changing the jail policy.')



def paths(profile):
    name = profile_name(profile)
    return CONFIG / 'cli-agents' / f'{name}.cfg', CONFIG / 'network-profiles' / f'{name}.json'


def inspect(profile):
    distribution = distro(Path('/etc/os-release').read_text(), platform.machine())
    jail, network = paths(profile)
    checks = [('NsJail binary', lambda: trusted_file(NSJAIL, executable=True)),
              ('Runtime image', lambda: rootfs(distribution)),
              ('Jail policy', lambda: trusted_file(jail)),
              ('Network policy', lambda: trusted_file(network))]
    checks += [(f'Service identity {name}', lambda name=name: account(name)) for name in USERS]
    checks += [(f'Network helper {helper}', lambda helper=helper: trusted_file(helper, executable=True))
               for helper in HELPERS]
    checks += [('TUN device for online profiles', lambda: require_tun())]
    healthy = True
    for label, check in checks:
        try:
            check()
        except (OSError, ValueError) as error:
            print(f'CHECK {label}: {error}')
            if label != 'TUN device for online profiles':
                healthy = False
        else:
            print(f'OK {label}')
    print('Run ap-runner doctor under the service user to verify the kernel boundary.')
    return 0 if healthy else 1


def require_tun():
    device = Path('/dev/net/tun')
    if not stat.S_ISCHR(device.stat().st_mode):
        raise ValueError('load/provision the distribution TUN device for online profiles')



class RefuseRedirects(request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        raise ValueError('upstream NsJail source unexpectedly redirected')


def open_upstream(url):
    tls = ssl.create_default_context(cafile='/etc/ssl/certs/ca-certificates.crt')
    opener = request.build_opener(request.ProxyHandler({}), RefuseRedirects(), request.HTTPSHandler(context=tls))
    with opener.open(url, timeout=20) as response:
        return response.read(SOURCE_LIMIT + 1)


def checked_source(project, revision, expected):
    data = open_upstream(f'https://codeload.github.com/google/{project}/tar.gz/{revision}')
    if len(data) > SOURCE_LIMIT or hashlib.sha256(data).hexdigest() != expected:
        raise ValueError(f'{project} source digest mismatch')
    return data


def build_command(builder, argv):
    if not builder.pw_uid or not builder.pw_gid:
        raise ValueError('NsJail source build requires a dedicated non-root builder')
    return ('/usr/bin/unshare', '--net', '--', '/usr/bin/setpriv',
            f'--reuid={builder.pw_uid}', f'--regid={builder.pw_gid}', '--clear-groups',
            '--inh-caps=-all', '--ambient-caps=-all', '--bounding-set=-all',
            '--no-new-privs', '--', *argv)


def compile_nsjail():
    archives = [(project, checked_source(project, revision, sha))
                for project, revision, sha in UPSTREAM_SOURCE]
    builder = account(BUILD_USER, create=True)
    with tempfile.TemporaryDirectory(prefix='nsjail-build-', dir=RUNTIME) as tmp:
        stage = Path(tmp)
        stage.chmod(0o755)
        work = stage / 'work'
        work.mkdir(mode=0o700)
        os.chown(work, builder.pw_uid, builder.pw_gid)
        # Keep the archives root-owned and inaccessible for writes by the builder.
        for name, data in archives:
            install_new(stage / f'{name}.tar.gz', data, 0o644)
        child_env = {'PATH': '/usr/sbin:/usr/bin:/sbin:/bin', 'LANG': 'C.UTF-8',
                     'HOME': str(work), 'TMPDIR': str(work)}
        for name, _ in archives:
            target = work if name == 'nsjail' else work / 'kafel'
            subprocess.run(build_command(builder, ('/usr/bin/tar', '-xzf', str(stage / f'{name}.tar.gz'),
                                                    '--strip-components=1', '--no-same-owner',
                                                    '--no-same-permissions', '-C', str(target))),
                           env=child_env, cwd=work, stdin=subprocess.DEVNULL, check=True, timeout=60)
        subprocess.run(build_command(builder, ('/usr/bin/make', '-j2')),
                       env=child_env, cwd=work, stdin=subprocess.DEVNULL, check=True, timeout=1200)
        # Do not execute the result here as root. Read a regular, builder-owned file once.
        output = work / 'nsjail'
        with os.fdopen(os.open(output, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), 'rb') as src:
            info = os.fstat(src.fileno())
            if not stat.S_ISREG(info.st_mode) or info.st_uid != builder.pw_uid:
                raise ValueError('NsJail build did not produce a regular file owned by the builder')
            data = src.read(64 * 1024 * 1024 + 1)
            if not data.startswith(b'\x7fELF') or len(data) > 64 * 1024 * 1024:
                raise ValueError('NsJail build did not produce a bounded ELF executable')
            return data


def ensure_nsjail(distribution, candidate, digest, build):
    present = os.path.lexists(NSJAIL)
    if present:
        trusted_file(NSJAIL, executable=True)
        if candidate is not None and hashlib.sha256(NSJAIL.read_bytes()).hexdigest() != digest:
            raise ValueError('existing NsJail differs; managed setup does not overwrite host executables')
    elif candidate is None and not build:
        raise ValueError('trusted /usr/bin/nsjail is missing; use --build-nsjail or supply a pinned binary')
    needs_build = not present and candidate is None
    ensure_packages(distribution, needs_build=needs_build)
    if present:
        return
    if needs_build:
        candidate = compile_nsjail()
        digest = hashlib.sha256(candidate).hexdigest()
    install_new(NSJAIL, candidate, 0o755)
    if hashlib.sha256(NSJAIL.read_bytes()).hexdigest() != digest:
        raise ValueError('installed NsJail does not match the expected digest')


def resolve_cli(driver, binary=None):
    """Resolve an operator-installed native executable or official npm launcher.

    Never execute a launcher, package script or vendor code as root, invoke npm,
    scan a home directory or copy an installation's data/credentials.
    """
    if driver not in ('codex', 'agy', 'claude'):
        raise ValueError('unknown CLI driver')
    if binary is None:
        discovered = shutil.which(driver, path='/usr/local/bin:/usr/bin:/bin')
        if not discovered:
            raise ValueError('CLI not discovered in system PATH; install using official vendor instructions and pass --binary')
        binary = Path(discovered)
    if not binary.is_absolute():
        raise ValueError('use the absolute vendor executable path')
    resolved = binary.resolve(strict=True)
    if is_native(resolved):
        return resolved
    # Official npm launchers are symlinks into these specific packages. Resolve
    # the native platform package used by the launcher instead of copying or
    # executing JavaScript. Older Codex wrappers ship vendor/ in the same tree.
    names = {'codex': '@openai/codex', 'claude': '@anthropic-ai/claude-code'}
    if driver in names:
        arch = {'x86_64': 'x64', 'aarch64': 'arm64'}.get(platform.machine())
        triple = {'x64': 'x86_64-unknown-linux-musl', 'arm64': 'aarch64-unknown-linux-musl'}.get(arch)
        if arch:
            for package in resolved.parents:
                if package.name != names[driver].split('/')[1] or package.parent.name != names[driver].split('/')[0]:
                    continue
                metadata = package / 'package.json'
                try:
                    with os.fdopen(os.open(metadata, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW), 'rb') as file:
                        if not stat.S_ISREG(os.fstat(file.fileno()).st_mode):
                            break
                        info = json.loads(file.read(65536))
                except (OSError, ValueError):
                    break
                if not isinstance(info, dict) or info.get('name') != names[driver]:
                    break
                vendor = package.parent / f'{package.name}-linux-{arch}'
                nested = package / 'node_modules' / names[driver].split('/')[0] / f'{package.name}-linux-{arch}'
                if driver == 'codex':
                    candidates = [root / 'vendor' / triple / subdir / 'codex'
                                  for root in (nested, vendor, package) for subdir in ('bin', 'codex')]
                else:
                    candidates = [root / subdir / 'claude' for root in (nested, vendor, package)
                                  for subdir in ('', 'bin')]
                for candidate in candidates:
                    if candidate.exists() and is_native(candidate.resolve(strict=True)):
                        return candidate.resolve(strict=True)
                break
    raise ValueError('use an official native Linux ELF or an installed official npm launcher with its native platform executable')


def is_native(path):
    # Open once and validate before reading. Never open FIFO/device as root.
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), 'rb') as src:
        info = os.fstat(src.fileno())
        return (stat.S_ISREG(info.st_mode) and bool(info.st_mode & 0o111)
                and not info.st_mode & 0o6002 and src.read(4) == b'\x7fELF')


def update_managed_file(path, data, mode):
    """Administrator-approved same-profile revalidation; no in-place writes."""
    trusted_file(path, executable=bool(mode & 0o111))
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as tmp:
        candidate = Path(tmp.name)
        try:
            os.fchmod(tmp.fileno(), mode)
            tmp.write(data)
            tmp.flush()
            os.fsync(tmp.fileno())
            os.replace(candidate, path)
        finally:
            candidate.unlink(missing_ok=True)


@contextmanager
def idle_subscription(user):
    """Prevent concurrent service-state account work during explicit revalidation.

    Operators using other --state directories must drain those workers first.
    """
    lock = Path(user.pw_dir) / 'cli-subscription.lock'
    fd = os.open(lock, os.O_CREAT | os.O_NOFOLLOW | os.O_RDWR | os.O_CLOEXEC | os.O_NONBLOCK, 0o600)
    with os.fdopen(fd, 'rb+') as guard:
        info = os.fstat(guard.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_uid not in (0, user.pw_uid) or info.st_mode & 0o077:
            raise ValueError('invalid subscription lifecycle lock')
        fcntl.flock(guard, fcntl.LOCK_EX | fcntl.LOCK_NB)
        os.fchown(guard.fileno(), user.pw_uid, user.pw_gid)
        yield


def tool_domain(value):
    if len(value) > 253 or not re.fullmatch(
            r'(?:\*\.)?(?:[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?\.)+[a-zA-Z](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?', value):
        raise argparse.ArgumentTypeError('use an explicit DNS host or subdomain pattern (*.example.com), not a global wildcard')
    return value.lower()


def read_cli_elf(binary):
    with os.fdopen(os.open(binary, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), 'rb') as src:
        info = os.fstat(src.fileno())
        if not stat.S_ISREG(info.st_mode) or not info.st_mode & 0o111 or info.st_mode & 0o6002:
            raise ValueError('expected a regular vendor executable without set-id or world write')
        data = src.read(512 * 1024 * 1024 + 1)
    if not data.startswith(b'\x7fELF') or len(data) > 512 * 1024 * 1024:
        raise ValueError('select a bounded native executable from the official vendor installation')
    return data


def integrate_cli(profile, driver, binary, version, user, *, allow_internet=False, revalidate=False, tool_domains=(), jail_limits=None):
    """Stage only an operator-installed executable; preserve account and policies."""
    if driver not in ('codex', 'agy', 'claude') or not version or not re.fullmatch(
            r'[A-Za-z0-9. ()_+-]{1,128}', version):
        raise ValueError('supply --cli and the exact locally observed --cli-version')
    binary = resolve_cli(driver, binary)
    data = read_cli_elf(binary)
    stage = RUNTIME / 'providers' / profile
    trusted_dir(stage, create=True)
    image = RUNTIME / 'rootfs'
    executable = f'/usr/local/bin/{driver}'
    trusted_dir(image / 'usr/local/bin', create=True)
    install_new(image / executable[1:], b'', 0o644)
    manifest = stage / 'profile.json'
    previous = None
    if os.path.lexists(manifest):
        trusted_file(manifest)
        previous = json.loads(manifest.read_text())
        if not isinstance(previous, dict) or previous.get('driver') != driver or previous.get('executable') != executable or previous.get('home') not in ('/runner-home', '/home/provider'):
            raise ValueError('profile is already configured for a different CLI or custom layout')
    # Previously configured gateway layouts keep their ephemeral home. New
    # direct profiles have an independent managed account, never a host home.
    home = previous['home'] if previous else '/home/provider'
    helper_data = None
    if driver == 'codex' and home == '/home/provider' and version == 'codex-cli 0.180.0':
        helper = stage / 'codex-code-mode-host'
        try:
            helper_data = read_cli_elf(binary.with_name(helper.name))
        except OSError as exc:
            raise ValueError('install codex-code-mode-host alongside the Codex executable') from exc
        if os.path.lexists(helper):
            trusted_file(helper, executable=True)
            if not revalidate and helper.read_bytes() != helper_data:
                raise ValueError('Codex helper changed; drain jobs and use --revalidate')
    fields = dict(previous or {}, driver=driver, executable=executable, home=home, version=version)
    if tool_domains:
        domains = list(dict.fromkeys(map(tool_domain, tool_domains)))
        if previous and domains != previous.get('tool_domains', []):
            raise ValueError('existing operator tool domains preserved; review and edit the local profile explicitly')
        fields['tool_domains'] = domains
    spec = json.dumps(fields).encode()
    staged = stage / driver
    binary_changed = False
    if os.path.lexists(staged):
        trusted_file(staged, executable=True)
        with staged.open('rb') as source:
            binary_changed = hashlib.file_digest(source, 'sha256').digest() != hashlib.sha256(data).digest()
    version_changed = previous is not None and previous.get('version') != version
    if (binary_changed or version_changed) and not revalidate:
        raise ValueError('CLI binary changed or version changed; drain jobs, use --revalidate on this profile and run Doctor')
    install_new(stage / 'dns', b'nameserver 1.1.1.1\nnameserver 1.0.0.1\noptions timeout:2 attempts:2\n', 0o644)
    trusted_file(image / 'etc/resolv.conf')
    mounts = f'mount {{ src: "{staged}" dst: "{executable}" is_bind: true rw: false nosuid: true nodev: true }}\n'
    mounts += f'mount {{ src: "{stage / "dns"}" dst: "/etc/resolv.conf" is_bind: true rw: false nosuid: true nodev: true }}\n'
    if home == '/home/provider':
        destination = '/home/provider/.codex' if driver == 'codex' else '/home/provider'
        trusted_dir(image / destination[1:], create=True)
        account_dir = stage / 'account'
        if not os.path.lexists(account_dir):
            with tempfile.TemporaryDirectory(dir=stage) as tmp:
                new = Path(tmp) / 'account'
                new.mkdir(mode=0o700)
                (new / 'runner-isolation-sentinel').write_bytes(b'boundary')
                if driver == 'agy':
                    bus_dir = new / '.runner-keyring'
                    bus_dir.mkdir(mode=0o700)
                    os.chown(bus_dir, user.pw_uid, user.pw_gid)
                os.chown(new, user.pw_uid, user.pw_gid)
                new.rename(account_dir)
        info = account_dir.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != user.pw_uid or info.st_gid != user.pw_gid or stat.S_IMODE(info.st_mode) != 0o700:
            raise ValueError('unsafe provider account directory')
        if driver == 'agy':
            # Existing service-owned account is writable by a running CLI; use
            # directory FDs and never follow a user-controlled symlink as root.
            fd = os.open(account_dir, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
            try:
                created = False
                try:
                    os.mkdir('.runner-keyring', mode=0o700, dir_fd=fd)
                    created = True
                except FileExistsError:
                    pass
                child = os.open('.runner-keyring', os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=fd)
                try:
                    if created:
                        os.fchown(child, user.pw_uid, user.pw_gid)
                    metadata = os.fstat(child)
                    if metadata.st_uid != user.pw_uid or metadata.st_gid != user.pw_gid or stat.S_IMODE(metadata.st_mode) != 0o700:
                        raise ValueError('AGY keyring socket directory must be private and service-owned')
                finally:
                    os.close(child)
            finally:
                os.close(fd)
        mounts += f'mount {{ src: "{account_dir}" dst: "{destination}" is_bind: true rw: true nosuid: true nodev: true }}\n'
    # Bubblewrap must write the UID map of its own child. Mount a fresh
    # procfs after the image, scoped to the jail PID namespace.
    policy = jail_policy(user.pw_uid, user.pw_gid, limits=jail_limits).replace(b'mount_proc: true', b'mount_proc: false')
    policy += b'mount { dst: "/proc" fstype: "proc" rw: true nosuid: true nodev: true }\n'
    policy += mounts.encode()
    legacy_policy = policy
    if helper_data is not None:
        policy += f'mount {{ src: "{helper}" dst: "/usr/local/bin/{helper.name}" is_bind: true rw: false nosuid: true nodev: true }}\n'.encode()
    jail, network = paths(profile)
    upgrade = False
    if os.path.lexists(jail):
        trusted_file(jail)
        existing = jail.read_bytes()
        # Only migrate the exact generated pre-helper policy under the idle lock.
        if revalidate and helper_data is not None:
            upgrade = existing == legacy_policy
            if jail_limits == {'address_space_mib': 16384}:
                # Explicit opt-in for V8 on the old stock 8 GiB profile only.
                upgrade |= existing == legacy_policy.replace(b'rlimit_as: 16384\n', b'rlimit_as: 8192\n')
        if existing != policy and not upgrade:
            raise ValueError('existing operator jail policy preserved; review the profile manually before integration')
    # Updating the executable and version is atomic per file. A crash between
    # the two leaves a version mismatch, rejected by Doctor and job preflight.
    if binary_changed:
        update_managed_file(staged, data, 0o755)
    else:
        install_new(staged, data, 0o755)
    if helper_data is not None:
        install_new(image / 'usr/local/bin' / helper.name, b'', 0o644)
        if revalidate and os.path.lexists(helper):
            update_managed_file(helper, helper_data, 0o755)
        else:
            install_new(helper, helper_data, 0o755)
    if upgrade:
        update_managed_file(jail, policy, 0o644)
    else:
        install_new(jail, policy, 0o644)
    install_new(network, PUBLIC_INTERNET if allow_internet else OFFLINE, 0o644)
    if allow_internet and network.read_bytes() != PUBLIC_INTERNET:
        print(f'Existing network policy preserved: {network}. Review it before enabling public web access.')
    if version_changed:
        update_managed_file(manifest, spec, 0o644)
    else:
        install_new(manifest, spec, 0o644)
    if binary_changed or version_changed:
        print(f'CLI profile {profile} revalidated locally; run Doctor before accepting jobs.')


def apply(profile, source, digest, build=True, packages=(), cli=None, allow_internet=False, revalidate=False, tool_domains=(), jail_limits=None):
    if os.geteuid() != 0:
        raise ValueError('apply must run as root; use plan or check without root')
    distribution = distro(Path('/etc/os-release').read_text(), platform.machine())
    jail, network = paths(profile)
    if source is not None or digest is not None:
        candidate = jail_artifact(source, digest)
    else:
        candidate = None
    if not build and candidate is None and not os.path.lexists(NSJAIL):
        raise ValueError('trusted /usr/bin/nsjail is missing; use --build-nsjail or supply a pinned binary')
    os.umask(0o022)
    trusted_dir(CONFIG, create=True)
    lock = CONFIG / '.managed-setup.lock'
    install_new(lock, b'', 0o600)
    with lock.open('rb') as handle:
        fcntl.flock(handle, fcntl.LOCK_EX)
        for directory in (RUNTIME, jail.parent, network.parent):
            trusted_dir(directory, create=True)
        ensure_nsjail(distribution, candidate, digest, build)
        user = account('ap-runner', create=True)
        rootfs(distribution, create=True, packages=packages)
        if cli:
            if revalidate:
                with idle_subscription(user):
                    integrate_cli(profile, *cli, user, allow_internet=allow_internet, revalidate=True, tool_domains=tool_domains, **({"jail_limits": jail_limits} if jail_limits else {}))
            else:
                integrate_cli(profile, *cli, user, allow_internet=allow_internet, tool_domains=tool_domains, **({"jail_limits": jail_limits} if jail_limits else {}))
        else:
            policy = jail_policy(user.pw_uid, user.pw_gid, limits=jail_limits)
            if allow_internet:
                # Same public DNS as native CLI profiles; never copy host resolver state.
                stage = RUNTIME / 'providers' / profile
                trusted_dir(stage, create=True)
                dns = stage / 'dns'
                install_new(dns, b'nameserver 1.1.1.1\nnameserver 1.0.0.1\noptions timeout:2 attempts:2\n', 0o644)
                policy += f'mount {{ src: "{dns}" dst: "/etc/resolv.conf" is_bind: true rw: false nosuid: true nodev: true }}\n'.encode()
            install_new(jail, policy, 0o644)
            install_new(network, PUBLIC_INTERNET if allow_internet else OFFLINE, 0o644)
            if (allow_internet and network.read_bytes() != PUBLIC_INTERNET) or ((allow_internet or jail_limits) and jail.read_bytes() != policy):
                raise ValueError('existing operator API policy preserved; review the profile before changing network or resource limits')
    return inspect(profile)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action', choices=('plan', 'check', 'apply'))
    parser.add_argument('--cli', choices=('codex', 'agy', 'claude'))
    parser.add_argument('--binary', type=Path)
    parser.add_argument('--cli-version')
    parser.add_argument('--revalidate', action='store_true', help='after draining jobs, update an existing staged CLI without changing its account or policy')
    parser.add_argument('--tool-domain', action='append', type=tool_domain, default=[], help='explicit native tool HTTPS host or subdomain pattern (repeatable; outer network policy still applies)')
    parser.add_argument('--allow-internet', action='store_true',
                        help='opt in to public web access when creating a named profile; does not change an existing policy')
    parser.add_argument('--profile', help='defaults to the driver for CLI integration, otherwise default')
    parser.add_argument('--nsjail-binary', type=Path)
    parser.add_argument('--nsjail-sha256')
    parser.add_argument('--build-nsjail', action='store_true', help='build pinned NsJail if absent (the default)')
    parser.add_argument('--runtime-package', action='append', type=package_name, default=[],
                        help='add a signed distro package to the initial jail image (repeatable)')
    parser.add_argument('--install-service', action='store_true', help='after successful setup, install the single native systemd unit without starting it')
    parser.add_argument('--runner-binary', type=Path, help='trusted absolute executable path for the native service')
    parser.add_argument('--job-cpu-seconds', type=int, help='per-process CPU time limit for a new jail profile')
    parser.add_argument('--job-address-space-mib', type=int, help='per-process virtual memory limit for a new jail profile')
    parser.add_argument('--job-file-mib', type=int, help='per-file size limit for a new jail profile')
    parser.add_argument('--job-max-cpus', type=int, help='CPU affinity count limit for a new jail profile')
    parser.add_argument('--job-cgroup-parent', help='operator-delegated cgroup v2 child for per-attempt aggregate limits')
    parser.add_argument('--job-cgroup-pids', type=int, help='per-attempt process/thread count, requires delegated cgroup')
    parser.add_argument('--job-cgroup-memory-mib', type=int, help='per-attempt aggregate memory limit, requires delegated cgroup')
    parser.add_argument('--job-cgroup-cpu-ms', type=int, help='per-attempt CPU milliseconds per second, requires delegated cgroup')
    args = parser.parse_args(argv)
    try:
        if args.install_service and args.action != 'apply':
            raise ValueError('--install-service only applies to apply')
        if args.runner_binary is not None and not args.install_service:
            raise ValueError('--runner-binary requires --install-service')
        jail_limits={key: value for key, value in (
            ('cpu_seconds',args.job_cpu_seconds),('address_space_mib',args.job_address_space_mib),
            ('file_mib',args.job_file_mib),('max_cpus',args.job_max_cpus),
            ('cgroup_parent',args.job_cgroup_parent),('cgroup_pids',args.job_cgroup_pids),
            ('cgroup_memory_mib',args.job_cgroup_memory_mib),('cgroup_cpu_ms',args.job_cgroup_cpu_ms)) if value is not None}
        if jail_limits:
            jail_policy(1,1,limits=jail_limits)  # validate before host changes
            if args.action=='check': raise ValueError('jail resource options apply to plan or apply')
        cli = (args.cli, args.binary, args.cli_version)
        profile = args.profile if args.profile is not None else args.cli or 'default'
        if any(cli) and (not args.cli or not args.cli_version or args.action != 'apply' or profile == 'default'):
            raise ValueError('CLI integration requires apply --cli DRIVER --cli-version VERSION and a non-default profile; --binary PATH if not in system PATH')
        if (args.revalidate or args.tool_domain) and not args.cli:
            raise ValueError('--revalidate and --tool-domain apply only to CLI integration')
        if args.allow_internet and (args.action != 'apply' or profile == 'default'):
            raise ValueError('--allow-internet requires apply with a named non-default profile')
        if args.build_nsjail and (args.nsjail_binary is not None or args.nsjail_sha256 is not None):
            raise ValueError('choose --build-nsjail or the pinned binary options, not both')
        if args.build_nsjail and args.action != 'apply':
            raise ValueError('--build-nsjail only applies to apply')
        if args.runtime_package and args.action == 'check':
            raise ValueError('--runtime-package applies to plan or apply')
        jail, network = paths(profile)
        if args.action == 'plan':
            if jail_limits: print('New jail resource limits: ' + ', '.join(f'{k}={v}' for k,v in jail_limits.items()))
            print(f'Provision distro packages, dedicated accounts ({", ".join(USERS)}), '
                  f'NsJail at {NSJAIL}, and a signed distro runtime in {RUNTIME}.')
            print('Build pinned official NsJail if needed, or supply a reviewed binary with its digest.')
            print('Runtime packages: ' + ', '.join(dict.fromkeys((*RUNTIME_PACKAGES, *args.runtime_package))))
            print(f'Create {jail} and an offline {network} only when absent.')
            print('Does not enable the Runner service, log in accounts, change kernel restrictions, or allow job Internet access.')
            return 0
        if args.action == 'check':
            return inspect(profile)
        result = apply(profile, args.nsjail_binary, args.nsjail_sha256, packages=args.runtime_package,
                     **({"cli": cli, "allow_internet": args.allow_internet} if args.cli else {"allow_internet": True} if args.allow_internet else {}),
                     **({"revalidate": True} if args.revalidate else {}),
                     **({"tool_domains": args.tool_domain} if args.tool_domain else {}),
                     **({"jail_limits": jail_limits} if jail_limits else {}))
        if result == 0 and args.install_service:
            install_service(args.runner_binary or RELEASE_BINARY)
        return result
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        print(f'managed setup: {error}', file=sys.stderr)
        return 1


if __name__ == '__main__':
    raise SystemExit(main())
