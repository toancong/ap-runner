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
import ssl
import stat
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import NamedTuple
from urllib import request

CONFIG = Path('/etc/ap-runner')
RUNTIME = Path('/opt/ap-runner/managed-runtime')
NSJAIL = Path('/usr/bin/nsjail')
OFFLINE = b'{"mode":"offline"}\n'
PUBLIC_INTERNET = b'{"mode":"public_internet"}\n'
USERS = ('ap-runner', 'ap-runner-cli')
RUNTIME_PACKAGES = ('ca-certificates', 'curl', 'git', 'nodejs', 'npm', 'python3', 'python3-venv',
                    'bubblewrap', 'socat')
PREREQUISITES = ('ca-certificates', 'curl', 'debootstrap', 'iproute2', 'nftables', 'slirp4netns', 'util-linux')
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


def bootstrap_command(distribution, target, packages=()):
    return ('/usr/bin/unshare', '--mount', '--propagation', 'private', '--',
            '/usr/sbin/debootstrap', '--variant=minbase', '--force-check-gpg',
            f'--keyring=/usr/share/keyrings/{distribution.keyring}.gpg',
            '--components=' + ('main,universe' if distribution.keyring.startswith('ubuntu-') else 'main'),
            '--include=' + ','.join(dict.fromkeys((*RUNTIME_PACKAGES, *packages))),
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
mount {{ dst: "/runner-home" fstype: "tmpfs" options: "size=134217728,mode=1777" rw: true nosuid: true nodev: true }}
mount {{ src: "/dev/null" dst: "/dev/null" is_bind: true rw: true nosuid: true }}
mount {{ src: "/dev/urandom" dst: "/dev/urandom" is_bind: true rw: false nosuid: true }}
'''.encode()


def rootfs(distribution, create=False, packages=()):
    root = RUNTIME / 'rootfs'
    # Stage under the trusted parent, never mount or copy the real host root.
    if create and not os.path.lexists(root):
        with tempfile.TemporaryDirectory(prefix='bootstrap-', dir=RUNTIME) as work:
            staged = Path(work) / 'rootfs'
            run(bootstrap_command(distribution, staged, packages))
            for entry in ('workspace', 'runner-home', 'runner-input', 'runner-output'):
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


def integrate_cli(profile, driver, binary, version, user, *, allow_internet=False):
    """Stage one local executable as data. Root never executes a vendor command."""
    if driver not in ('codex', 'agy', 'claude') or not binary or not version or not re.fullmatch(
            r'[A-Za-z0-9. ()_+-]{1,128}', version):
        raise ValueError('supply --cli, --binary and the exact --cli-version')
    if not binary.is_absolute():
        raise ValueError('use the absolute vendor executable path')
    with os.fdopen(os.open(binary.resolve(strict=True), os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), 'rb') as src:
        info = os.fstat(src.fileno())
        if not stat.S_ISREG(info.st_mode) or not info.st_mode & 0o111 or info.st_mode & 0o6002:
            raise ValueError('expected a regular vendor executable without set-id or world write')
        data = src.read(512 * 1024 * 1024 + 1)
    if not data.startswith(b'\x7fELF') or len(data) > 512 * 1024 * 1024:
        raise ValueError('select the standalone Linux ELF from the official vendor installation')
    stage = RUNTIME / 'providers' / profile
    trusted_dir(stage, create=True)
    image = RUNTIME / 'rootfs'
    executable = f'/usr/local/bin/{driver}'
    trusted_dir(image / 'usr/local/bin', create=True)
    install_new(image / executable[1:], b'', 0o644)
    install_new(stage / driver, data, 0o755)
    with (stage / driver).open('rb') as staged:
        digest = hashlib.file_digest(staged, 'sha256').digest()
    if digest != hashlib.sha256(data).digest():
        raise ValueError('CLI binary changed; select a fresh --profile and revalidate')
    install_new(stage / 'dns', b'nameserver 1.1.1.1\nnameserver 1.0.0.1\noptions timeout:2 attempts:2\n', 0o644)
    trusted_file(image / 'etc/resolv.conf')
    mounts = f'mount {{ src: "{stage / driver}" dst: "{executable}" is_bind: true rw: false nosuid: true nodev: true }}\n'
    mounts += f'mount {{ src: "{stage / "dns"}" dst: "/etc/resolv.conf" is_bind: true rw: false nosuid: true nodev: true }}\n'
    home = '/runner-home'
    if driver == 'codex':
        home = '/home/provider'
        trusted_dir(image / 'home/provider/.codex', create=True)
        account_dir = stage / 'account'
        if not os.path.lexists(account_dir):
            with tempfile.TemporaryDirectory(dir=stage) as tmp:
                new = Path(tmp) / 'account'
                new.mkdir(mode=0o700)
                (new / 'runner-isolation-sentinel').write_bytes(b'boundary')
                os.chown(new, user.pw_uid, user.pw_gid)
                new.rename(account_dir)
        info = account_dir.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != user.pw_uid or stat.S_IMODE(info.st_mode) != 0o700:
            raise ValueError('unsafe provider account directory')
        mounts += f'mount {{ src: "{account_dir}" dst: "/home/provider/.codex" is_bind: true rw: true nosuid: true nodev: true }}\n'
    # Bubblewrap must write the UID map of its own child. Mount a fresh
    # procfs after the image, scoped to the jail PID namespace.
    policy = jail_policy(user.pw_uid, user.pw_gid).replace(b'mount_proc: true', b'mount_proc: false')
    policy += b'mount { dst: "/proc" fstype: "proc" rw: true nosuid: true nodev: true }\n'
    policy += mounts.encode()
    jail, network = paths(profile)
    manifest = stage / 'profile.json'
    spec = json.dumps(dict(driver=driver, executable=executable, home=home, version=version)).encode()
    for path, content in [(jail, policy), (manifest, spec)]:
        if os.path.lexists(path):
            trusted_file(path)
            if path.read_bytes() != content:
                raise ValueError('profile already configured differently; select a fresh --profile')
    install_new(jail, policy, 0o644)
    install_new(network, PUBLIC_INTERNET if allow_internet else OFFLINE, 0o644)
    if allow_internet and network.read_bytes() != PUBLIC_INTERNET:
        print(f'Existing network policy preserved: {network}. Review it before enabling public web access.')
    install_new(manifest, spec, 0o644)


def apply(profile, source, digest, build=True, packages=(), cli=None, allow_internet=False):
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
        user, _ = (account(name, create=True) for name in USERS)
        rootfs(distribution, create=True, packages=packages)
        if cli:
            integrate_cli(profile, *cli, user, allow_internet=allow_internet)
        else:
            install_new(network, OFFLINE, 0o644)
            install_new(jail, jail_policy(user.pw_uid, user.pw_gid), 0o644)
    return inspect(profile)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action', choices=('plan', 'check', 'apply'))
    parser.add_argument('--cli', choices=('codex', 'agy', 'claude'))
    parser.add_argument('--binary', type=Path)
    parser.add_argument('--cli-version')
    parser.add_argument('--allow-internet', action='store_true',
                        help='opt in to public web access when creating a CLI profile; does not change an existing policy')
    parser.add_argument('--profile', help='defaults to the driver for CLI integration, otherwise default')
    parser.add_argument('--nsjail-binary', type=Path)
    parser.add_argument('--nsjail-sha256')
    parser.add_argument('--build-nsjail', action='store_true', help='build pinned NsJail if absent (the default)')
    parser.add_argument('--runtime-package', action='append', type=package_name, default=[],
                        help='add a signed distro package to the initial jail image (repeatable)')
    args = parser.parse_args(argv)
    try:
        cli = (args.cli, args.binary, args.cli_version)
        profile = args.profile if args.profile is not None else args.cli or 'default'
        if any(cli) and (not all(cli) or args.action != 'apply' or profile == 'default'):
            raise ValueError('CLI integration requires apply --cli DRIVER --binary PATH --cli-version VERSION and a non-default profile')
        if args.allow_internet and not args.cli:
            raise ValueError('--allow-internet only applies to CLI integration')
        if args.build_nsjail and (args.nsjail_binary is not None or args.nsjail_sha256 is not None):
            raise ValueError('choose --build-nsjail or the pinned binary options, not both')
        if args.build_nsjail and args.action != 'apply':
            raise ValueError('--build-nsjail only applies to apply')
        if args.runtime_package and args.action == 'check':
            raise ValueError('--runtime-package applies to plan or apply')
        jail, network = paths(profile)
        if args.action == 'plan':
            print(f'Provision distro packages, dedicated accounts ({", ".join(USERS)}), '
                  f'NsJail at {NSJAIL}, and a signed distro runtime in {RUNTIME}.')
            print('Build pinned official NsJail if needed, or supply a reviewed binary with its digest.')
            print('Runtime packages: ' + ', '.join(dict.fromkeys((*RUNTIME_PACKAGES, *args.runtime_package))))
            print(f'Create {jail} and an offline {network} only when absent.')
            print('Does not enable the Runner service, log in accounts, change kernel restrictions, or allow job Internet access.')
            return 0
        if args.action == 'check':
            return inspect(profile)
        return apply(profile, args.nsjail_binary, args.nsjail_sha256, packages=args.runtime_package,
                     **({"cli": cli, "allow_internet": args.allow_internet} if args.cli else {}))
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        print(f'managed setup: {error}', file=sys.stderr)
        return 1


if __name__ == '__main__':
    raise SystemExit(main())
