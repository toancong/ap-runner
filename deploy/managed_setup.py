#!/usr/bin/env python3
"""Explicit host bootstrap for the default closed managed sandbox on Linux."""

import argparse
import errno
import fcntl
import grp
import hashlib
import os
import platform
import pwd
import re
import stat
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import NamedTuple

CONFIG = Path('/etc/ap-runner')
RUNTIME = Path('/opt/ap-runner/managed-runtime')
NSJAIL = Path('/usr/bin/nsjail')
OFFLINE = b'{"mode":"offline"}\n'
USERS = ('ap-runner', 'ap-runner-cli')
PREREQUISITES = ('ca-certificates', 'curl', 'debootstrap', 'nodejs', 'npm', 'nftables', 'slirp4netns', 'util-linux')
HELPERS = (Path('/usr/bin/unshare'), Path('/usr/bin/nsenter'),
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


def bootstrap_command(distribution, target):
    return ('/usr/bin/unshare', '--mount', '--propagation', 'private', '--',
            '/usr/sbin/debootstrap', '--variant=minbase', '--force-check-gpg',
            f'--keyring=/usr/share/keyrings/{distribution.keyring}.gpg',
            '--components=' + ('main,universe' if distribution.keyring.startswith('ubuntu-') else 'main'),
            '--include=ca-certificates,curl,git,nodejs,npm,python3,python3-venv',
            distribution.codename, str(target), distribution.mirror)


def env():
    return {'PATH': '/usr/sbin:/usr/bin:/sbin:/bin', 'LANG': 'C.UTF-8', 'HOME': '/root',
            'DEBIAN_FRONTEND': 'noninteractive'}


def run(argv):
    return subprocess.run(argv, env=env(), check=True, stdin=subprocess.DEVNULL)


def installed(package):
    result = subprocess.run(('/usr/bin/dpkg-query', '-W', '-f=${db:Status-Status}', package),
                            check=False, env=env(), text=True, capture_output=True)
    return result.returncode == 0 and result.stdout == 'installed'


def ensure_packages(distribution):
    keyring_package = 'ubuntu-keyring' if distribution.keyring.startswith('ubuntu-') else distribution.keyring
    missing = [p for p in (*PREREQUISITES, keyring_package) if not installed(p)]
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


def jail_policy(uid, gid):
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
rlimit_as: 8192
rlimit_cpu: 120
rlimit_core: 0
rlimit_fsize: 128
rlimit_nofile: 256
uidmap {{ inside_id: "{uid}" outside_id: "{uid}" count: 1 }}
gidmap {{ inside_id: "{gid}" outside_id: "{gid}" count: 1 }}
mount {{ src: "{RUNTIME / 'rootfs'}" dst: "/" is_bind: true rw: false nosuid: true nodev: true }}
mount {{ dst: "/tmp" fstype: "tmpfs" options: "size=134217728,mode=1777" rw: true nosuid: true nodev: true }}
'''.encode()


def rootfs(distribution, create=False):
    root = RUNTIME / 'rootfs'
    # Stage under the trusted parent, never mount or copy the real host root.
    if create and not os.path.lexists(root):
        with tempfile.TemporaryDirectory(prefix='bootstrap-', dir=RUNTIME) as work:
            staged = Path(work) / 'rootfs'
            run(bootstrap_command(distribution, staged))
            for entry in ('workspace', 'runner-input', 'runner-output'):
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
            staged.rename(root)
    trusted_dir(root)
    marker = root / '.runner-managed-image'
    trusted_file(marker)
    if marker.read_text().strip() != distribution.codename:
        raise ValueError('managed root filesystem does not match the installed distribution')
    for entry in ('workspace', 'runner-input', 'runner-output'):
        trusted_dir(root / entry)
    trusted_file(root / 'runner-bin')
    trusted_file(root / 'usr/bin/true', executable=True)
    trusted_file(root / 'etc/ssl/certs/ca-certificates.crt')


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
    print('Filesystem checks only. Run a managed job under the service user to verify the kernel boundary.')
    return 0 if healthy else 1


def require_tun():
    device = Path('/dev/net/tun')
    if not stat.S_ISCHR(device.stat().st_mode):
        raise ValueError('load/provision the distribution TUN device for online profiles')


def apply(profile, source, digest):
    if os.geteuid() != 0:
        raise ValueError('apply must run as root; use plan or check without root')
    distribution = distro(Path('/etc/os-release').read_text(), platform.machine())
    jail, network = paths(profile)
    if source is not None or digest is not None:
        candidate = jail_artifact(source, digest)
    else:
        candidate = None
    if os.path.lexists(NSJAIL):
        trusted_file(NSJAIL, executable=True)
        if candidate is not None and hashlib.sha256(NSJAIL.read_bytes()).hexdigest() != digest:
            raise ValueError('existing NsJail differs; managed setup does not overwrite host executables')
    elif candidate is None:
        raise ValueError('trusted /usr/bin/nsjail is missing; supply --nsjail-binary and --nsjail-sha256')
    os.umask(0o022)
    trusted_dir(CONFIG, create=True)
    lock = CONFIG / '.managed-setup.lock'
    install_new(lock, b'', 0o600)
    with lock.open('rb') as handle:
        fcntl.flock(handle, fcntl.LOCK_EX)
        ensure_packages(distribution)
        if candidate is not None:
            install_new(NSJAIL, candidate, 0o755)
            if hashlib.sha256(NSJAIL.read_bytes()).hexdigest() != digest:
                raise ValueError('installed NsJail does not match the expected digest')
        for directory in (RUNTIME, jail.parent, network.parent):
            trusted_dir(directory, create=True)
        user, _ = (account(name, create=True) for name in USERS)
        rootfs(distribution, create=True)
        # A second invocation must not reset an approved online policy or jail.
        install_new(network, OFFLINE, 0o644)
        install_new(jail, jail_policy(user.pw_uid, user.pw_gid), 0o644)
    return inspect(profile)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action', choices=('plan', 'check', 'apply'))
    parser.add_argument('--profile', default='default')
    parser.add_argument('--nsjail-binary', type=Path)
    parser.add_argument('--nsjail-sha256')
    args = parser.parse_args(argv)
    try:
        jail, network = paths(args.profile)
        if args.action == 'plan':
            print(f'Provision distro packages, dedicated accounts ({", ".join(USERS)}), '
                  f'NsJail at {NSJAIL}, and a signed distro runtime in {RUNTIME}.')
            print(f'Create {jail} and an offline {network} only when absent.')
            print('Does not enable the Runner service, log in accounts, change kernel restrictions, or allow job Internet access.')
            return 0
        if args.action == 'check':
            return inspect(args.profile)
        return apply(args.profile, args.nsjail_binary, args.nsjail_sha256)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        print(f'managed setup: {error}', file=sys.stderr)
        return 1


if __name__ == '__main__':
    raise SystemExit(main())
