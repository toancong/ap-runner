#!/usr/bin/env python3
"""Offline host-setup policy and command tests. Never mutate the real host."""
import pathlib
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import managed_setup as setup


class ManagedSetupTest(unittest.TestCase):
    def test_rejects_unsafe_profile(self):
        for invalid in ('../other', 'default.cfg', 'A', '', 'x' * 65):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                setup.profile_name(invalid)

    def test_bootstrap_is_signed_and_uses_only_data_path(self):
        ubuntu = setup.distro('ID=ubuntu\nVERSION_CODENAME=noble\n', 'x86_64')
        args = setup.bootstrap_command(ubuntu, pathlib.Path('/opt/ap-runner/tmp/rootfs'))
        self.assertEqual(args[:6], ('/usr/bin/unshare', '--mount', '--propagation', 'private', '--', '/usr/sbin/debootstrap'))
        self.assertIn('--force-check-gpg', args)
        self.assertIn('--keyring=/usr/share/keyrings/ubuntu-archive-keyring.gpg', args)
        self.assertIn('--variant=minbase', args)
        self.assertEqual(args[-3:], ('noble', '/opt/ap-runner/tmp/rootfs', 'https://archive.ubuntu.com/ubuntu'))
        with self.assertRaises(ValueError):
            setup.distro('ID=unknown\nVERSION_CODENAME=stable\n', 'x86_64')

    def test_policy_uses_nested_namespaces_and_offline_default(self):
        config = setup.jail_policy(997, 998).decode()
        for field in ('clone_newuser', 'clone_newns', 'clone_newpid', 'clone_newnet'):
            self.assertIn(f'{field}: true', config)
        self.assertIn('mount_proc: true', config)
        self.assertIn('keep_caps: false', config)
        self.assertIn('inside_id: "997" outside_id: "997"', config)
        self.assertIn('inside_id: "998" outside_id: "998"', config)
        self.assertIn('dst: "/" is_bind: true rw: false', config)
        self.assertNotIn('/var/lib/ap-runner', config)
        self.assertNotIn('keep_env: true', config)
        self.assertEqual(setup.OFFLINE, b'{"mode":"offline"}\n')

    def test_operator_limits_are_numeric_and_keep_isolation(self):
        config = setup.jail_policy(997, 998, limits={'cpu_seconds': 600, 'address_space_mib': 4096,
                                                       'file_mib': 512, 'max_cpus': 2}).decode()
        for field in ('rlimit_cpu: 600', 'rlimit_as: 4096', 'rlimit_fsize: 512', 'max_cpus: 2',
                      'clone_newpid: true', 'clone_newnet: true', 'keep_caps: false'):
            self.assertIn(field, config)
        for invalid in ({'cpu_seconds': 0}, {'file_mib': '1\nkeep_caps: true'}, {'unknown': 1}, {'max_cpus': 257}):
            with self.assertRaises(ValueError):
                setup.jail_policy(997, 998, limits=invalid)

    def test_aggregate_jail_limits_require_delegated_cgroup_not_host_root(self):
        parent = '/sys/fs/cgroup/system.slice/ap-runner-native.service/jobs'
        policy = setup.jail_policy(997, 998, limits={'cgroup_parent':parent, 'cgroup_pids':16,
                                                     'cgroup_memory_mib':256, 'cgroup_cpu_ms':500}).decode()
        for expected in ('use_cgroupv2: true', f'cgroupv2_mount: "{parent}"', 'cgroup_pids_max: 16',
                         'cgroup_mem_max: 268435456', 'cgroup_cpu_ms_per_sec: 500'):
            self.assertIn(expected, policy)
        self.assertNotIn('dst: "/sys/fs/cgroup"', policy)
        for invalid in ({'cgroup_pids':16}, {'cgroup_parent':parent}, {'cgroup_parent':'/sys/fs/cgroup','cgroup_pids':16},
                        {'cgroup_parent':'/sys/fs/cgroup/../host','cgroup_cpu_ms':500}):
            with self.assertRaises(ValueError):
                setup.jail_policy(997, 998, limits=invalid)

    def test_apply_adds_cli_home_mountpoint_to_earlier_runtime(self):
        distro = setup.distro('ID=debian\nVERSION_CODENAME=trixie\n', 'x86_64')
        with tempfile.TemporaryDirectory() as directory:
            runtime = pathlib.Path(directory)
            image = runtime / 'rootfs'
            image.mkdir()
            (image / '.runner-managed-image').write_text('trixie\n')

            def check_dir(path, create=False):
                if create:
                    path.mkdir()

            with patch.object(setup, 'RUNTIME', runtime), patch.object(setup, 'trusted_file'), \
                 patch.object(setup, 'trusted_dir', side_effect=check_dir), patch.object(setup, 'run') as run:
                setup.rootfs(distro, create=True)
            self.assertTrue((image / 'runner-home').is_dir())
            run.assert_not_called()

    def test_plan_never_calls_mutating_functions(self):
        with patch.object(setup, 'apply') as apply, patch.object(setup, 'inspect') as inspect:
            self.assertEqual(setup.main(['plan']), 0)
        apply.assert_not_called()
        inspect.assert_not_called()

    def test_apply_defaults_to_pinned_nsjail_and_passes_runtime_packages(self):
        with patch.object(setup, 'apply', return_value=0) as apply:
            self.assertEqual(setup.main(['apply', '--runtime-package', 'ffmpeg']), 0)
        apply.assert_called_once_with('default', None, None, packages=['ffmpeg'])
        self.assertIs(setup.apply.__defaults__[0], True)

    def test_cli_profile_defaults_to_driver_and_public_egress_is_opt_in(self):
        args = ['apply', '--cli', 'codex', '--binary', '/tmp/vendor', '--cli-version', 'codex-cli 0.180.0']
        spec = ('codex', pathlib.Path('/tmp/vendor'), 'codex-cli 0.180.0')
        with patch.object(setup, 'apply', return_value=0) as apply:
            self.assertEqual(setup.main(args), 0)
            apply.assert_called_once_with('codex', None, None, packages=[], cli=spec, allow_internet=False)
        with patch.object(setup, 'apply', return_value=0) as apply:
            self.assertEqual(setup.main([*args, '--allow-internet', '--profile', 'reviewed']), 0)
            apply.assert_called_once_with('reviewed', None, None, packages=[], cli=spec, allow_internet=True)
        with patch.object(setup, 'apply') as apply, patch('sys.stderr'):
            self.assertEqual(setup.main(['apply', '--allow-internet']), 1)
            apply.assert_not_called()

    def test_api_public_internet_is_explicit_on_named_profile(self):
        with patch.object(setup, 'apply', return_value=0) as apply:
            self.assertEqual(setup.main(['apply', '--profile', 'api', '--allow-internet']), 0)
            apply.assert_called_once_with('api', None, None, packages=[], allow_internet=True)
        with patch.object(setup, 'apply') as apply, patch('sys.stderr'):
            self.assertEqual(setup.main(['apply', '--allow-internet']), 1)
            apply.assert_not_called()

    def test_default_discovery_resolves_native_symlink(self):
        with tempfile.TemporaryDirectory() as directory:
            path = pathlib.Path(directory)
            binary = path / 'vendor-native'
            binary.write_bytes(b'\x7fELFfixture')
            binary.chmod(0o755)
            wrapper = path / 'codex'
            wrapper.symlink_to(binary)
            with patch.object(setup.shutil, 'which', return_value=str(wrapper)):
                self.assertEqual(setup.resolve_cli('codex', None), binary)

    def test_codex_official_npm_wrapper_resolves_platform_binary(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory) / 'node_modules/@openai'
            package = root / 'codex'
            wrapper = package / 'bin/codex.js'
            wrapper.parent.mkdir(parents=True)
            (package / 'package.json').write_text('{"name":"@openai/codex"}')
            wrapper.write_bytes(b'#!/usr/bin/env node\n')
            wrapper.chmod(0o755)
            native = root / 'codex-linux-x64/vendor/x86_64-unknown-linux-musl/bin/codex'
            native.parent.mkdir(parents=True)
            native.write_bytes(b'\x7fELFfixture')
            native.chmod(0o755)
            with patch.object(setup.platform, 'machine', return_value='x86_64'):
                self.assertEqual(setup.resolve_cli('codex', wrapper), native)
            native.unlink()
            with self.assertRaisesRegex(ValueError, 'official'):
                setup.resolve_cli('codex', wrapper)

    def test_unrelated_script_is_not_executed_or_staged(self):
        with tempfile.TemporaryDirectory() as directory:
            script = pathlib.Path(directory) / 'codex'
            script.write_bytes(b'#!/bin/sh\nexit 0\n')
            script.chmod(0o755)
            with patch.object(setup.subprocess, 'run') as run, self.assertRaisesRegex(ValueError, 'official'):
                setup.resolve_cli('codex', script)
            run.assert_not_called()

    def test_claude_official_npm_wrapper_and_native_symlink_resolve(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory) / 'node_modules/@anthropic-ai'
            package = root / 'claude-code'
            wrapper = package / 'cli-wrapper.cjs'
            wrapper.parent.mkdir(parents=True)
            (package / 'package.json').write_text('{"name":"@anthropic-ai/claude-code"}')
            wrapper.write_bytes(b'#!/usr/bin/env node\n')
            wrapper.chmod(0o755)
            native = root / 'claude-code-linux-arm64/claude'
            native.parent.mkdir(parents=True)
            native.write_bytes(b'\x7fELFfixture')
            native.chmod(0o755)
            with patch.object(setup.platform, 'machine', return_value='aarch64'):
                self.assertEqual(setup.resolve_cli('claude', wrapper), native)

    def test_tool_domains_are_explicit_and_advanced_config(self):
        self.assertEqual(setup.tool_domain('*.Example.com'), '*.example.com')
        self.assertEqual(setup.tool_domain('registry.npmjs.org'), 'registry.npmjs.org')
        for bad in ('*', 'http://host.example', '127.0.0.1', '*.local', 'foo bar.com'):
            with self.subTest(domain=bad), self.assertRaises(setup.argparse.ArgumentTypeError):
                setup.tool_domain(bad)
        with patch.object(setup, 'apply', return_value=0) as apply:
            self.assertEqual(setup.main(['apply', '--cli', 'claude', '--cli-version', '2.1.357',
                                         '--tool-domain', '*.example.com']), 0)
        self.assertEqual(apply.call_args.kwargs['tool_domains'], ['*.example.com'])

    def test_runtime_package_arguments_are_data_and_deduplicated(self):
        distro = setup.distro('ID=debian\nVERSION_CODENAME=trixie\n', 'x86_64')
        args = setup.bootstrap_command(distro, pathlib.Path('/tmp/rootfs'), ['ffmpeg', 'python3'])
        included = next(arg for arg in args if arg.startswith('--include='))
        self.assertIn('ffmpeg', included.removeprefix('--include=').split(','))
        self.assertEqual(included.removeprefix('--include=').split(',').count('python3'), 1)
        for invalid in ('-y', 'ffmpeg,remote', 'file:/tmp/example'):
            with self.assertRaises(setup.argparse.ArgumentTypeError):
                setup.package_name(invalid)

    def test_nonroot_application_is_rejected_before_any_changes(self):
        with patch.object(setup.os, 'geteuid', return_value=1000), patch.object(setup, 'trusted_dir') as path:
            with self.assertRaisesRegex(ValueError, 'must run as root'):
                setup.apply('default', None, None)
        path.assert_not_called()

    def test_unmatched_nsjail_digest_is_rejected(self):
        data = b'\x7fELF' + b'x' * 100
        self.assertRaisesRegex(ValueError, 'SHA-256', setup.verify_jail_bytes, data, '0' * 64)
        self.assertRaisesRegex(ValueError, 'ELF', setup.verify_jail_bytes, b'not ELF', '0' * 64)

    def test_apt_uses_only_fixed_dependencies_and_cleared_environment(self):
        calls = []
        def run(argv, **opts):
            calls.append((argv, opts))
            return subprocess.CompletedProcess(argv, 0)
        distro = setup.distro('ID=debian\nVERSION_CODENAME=trixie\n', 'x86_64')
        with patch.object(setup, 'installed', return_value=False), patch.object(setup.subprocess, 'run', side_effect=run):
            setup.ensure_packages(distro)
        self.assertEqual(calls[0][0], ('/usr/bin/apt-get', 'update'))
        self.assertEqual(setup.env(), calls[1][1]['env'])
        self.assertEqual(calls[1][0][0:4], ('/usr/bin/apt-get', 'install', '-y', '--no-install-recommends'))
        self.assertIn('nftables', calls[1][0])
        self.assertIn('slirp4netns', calls[1][0])
        self.assertIn('debian-archive-keyring', calls[1][0])


    def test_source_build_verifies_bytes_before_extraction(self):
        data = b'fixture bytes'
        with patch.object(setup, 'open_upstream', return_value=data) as get:
            self.assertEqual(setup.checked_source('nsjail', 'abc', setup.hashlib.sha256(data).hexdigest()), data)
            with self.assertRaisesRegex(ValueError, 'digest mismatch'):
                setup.checked_source('nsjail', 'abc', '0' * 64)
            get.assert_called_with('https://codeload.github.com/google/nsjail/tar.gz/abc')

    def test_build_runs_offline_under_dedicated_nonroot_identity(self):
        from types import SimpleNamespace
        build = SimpleNamespace(pw_uid=977, pw_gid=978)
        command = setup.build_command(build, ('/usr/bin/make', '-j2'))
        self.assertEqual(command[:4], ('/usr/bin/unshare', '--net', '--', '/usr/bin/setpriv'))
        for arg in ('--reuid=977', '--regid=978', '--clear-groups', '--inh-caps=-all',
                    '--ambient-caps=-all', '--bounding-set=-all', '--no-new-privs'):
            self.assertIn(arg, command)
        self.assertEqual(command[-2:], ('/usr/bin/make', '-j2'))
        with self.assertRaisesRegex(ValueError, 'non-root builder'):
            setup.build_command(SimpleNamespace(pw_uid=0, pw_gid=0), ('/usr/bin/make',))

    def test_installed_binary_skips_source_build_and_build_dependencies(self):
        distro = setup.distro('ID=debian\nVERSION_CODENAME=trixie\n', 'x86_64')
        with patch.object(setup.os.path, 'lexists', return_value=True), patch.object(setup, 'trusted_file') as verify, \
             patch.object(setup, 'ensure_packages') as deps, patch.object(setup, 'compile_nsjail') as compile:
            setup.ensure_nsjail(distro, None, None, True)
        verify.assert_called_once_with(setup.NSJAIL, executable=True)
        deps.assert_called_once_with(distro, needs_build=False)
        compile.assert_not_called()

    def test_build_and_binary_inputs_are_mutually_exclusive(self):
        with patch.object(setup, 'apply') as apply, patch('sys.stderr'):
            self.assertEqual(setup.main(['apply', '--build-nsjail', '--nsjail-binary', '/tmp/fixture']), 1)
        apply.assert_not_called()



class NativeServiceTest(unittest.TestCase):
    def test_unit_matches_packaged_service_and_is_controller_neutral(self):
        unit = setup.native_unit(setup.RELEASE_BINARY)
        self.assertEqual(unit, pathlib.Path(__file__).with_name('ap-runner-native.service').read_bytes())
        self.assertIn(b'ExecStart=/opt/ap-runner/current/ap-runner daemon --state /var/lib/ap-runner\n', unit)
        self.assertIn(b'WantedBy=multi-user.target', unit)
        self.assertNotIn(b'RUNNER_ALIAS', unit)
        self.assertNotIn(b'ExecStartPre=', unit)
        self.assertNotIn(b'EnvironmentFile=', unit)
        self.assertIn(b'KillMode=mixed', unit)
        self.assertIn(b'RemainAfterExit=yes', unit)

    def test_service_install_is_repeatable_and_migrates_only_exact_shipped_legacy_unit(self):
        with tempfile.TemporaryDirectory() as directory:
            unit = pathlib.Path(directory) / 'runner.service'
            unit.write_bytes(setup.LEGACY_NATIVE_UNIT)
            updates = []
            def install(path, data, mode):
                if not path.exists():
                    path.write_bytes(data)
            def replace(path, data, mode):
                updates.append(path)
                path.write_bytes(data)
            with patch.object(setup, 'SYSTEMD_UNIT', unit), patch.object(setup, 'CONFIG', unit.parent), \
                 patch.object(setup.os, 'geteuid', return_value=0), \
                 patch.object(setup, 'validate_runner_binary'), \
                 patch.object(setup, 'trusted_dir'), patch.object(setup, 'trusted_file'), \
                 patch.object(setup, 'install_new', side_effect=install), \
                 patch.object(setup, 'update_managed_file', side_effect=replace), \
                 patch.object(setup, 'require_inactive_legacy_unit') as inactive, \
                 patch.object(setup, 'run') as run:
                inactive.side_effect = ValueError("legacy Runner must be drained")
                with self.assertRaisesRegex(ValueError, "must be drained"):
                    setup.install_service(setup.RELEASE_BINARY)
                self.assertEqual(unit.read_bytes(), setup.LEGACY_NATIVE_UNIT)
                self.assertEqual(updates, [])
                inactive.side_effect = None
                setup.install_service(setup.RELEASE_BINARY)
                setup.install_service(setup.RELEASE_BINARY)
                self.assertEqual(updates, [unit])
                self.assertEqual(unit.read_bytes(), setup.native_unit(setup.RELEASE_BINARY))
                self.assertEqual(run.call_args_list, [
                    unittest.mock.call(('/usr/bin/systemctl', 'daemon-reload')),
                    unittest.mock.call(('/usr/bin/systemctl', 'daemon-reload')),
                ])
                unit.write_text('# operator-owned unit\n')
                with self.assertRaisesRegex(ValueError, 'operator'):
                    setup.install_service(setup.RELEASE_BINARY)
                self.assertEqual(unit.read_text(), '# operator-owned unit\n')

    def test_install_requires_successful_host_bootstrap(self):
        with patch.object(setup, 'apply', return_value=1), patch.object(setup, 'install_service') as service:
            self.assertEqual(setup.main(['apply', '--install-service']), 1)
            service.assert_not_called()
        with patch.object(setup, 'apply', return_value=0), patch.object(setup, 'install_service') as service:
            self.assertEqual(setup.main(['apply', '--install-service']), 0)
            service.assert_called_once_with(setup.RELEASE_BINARY)

    def test_service_exec_path_rejects_shell_and_systemd_expansion(self):
        for path in ('relative', '/tmp/../bin/runner', '/tmp/runner name', '/tmp/runner%h', '/tmp/runner\nExecStart=evil'):
            with self.subTest(path=path), self.assertRaises(ValueError):
                setup.native_unit(pathlib.Path(path))

class IntegrationTest(unittest.TestCase):
    def test_integration_is_repeatable_and_never_runs_vendor_code_as_root(self):
        from types import SimpleNamespace
        import os
        import json
        with tempfile.TemporaryDirectory() as work:
            root = pathlib.Path(work)
            binary = root / 'vendor'
            binary.write_bytes(b'\x7fELFfixture')
            binary.chmod(0o755)
            user = SimpleNamespace(pw_uid=os.getuid(), pw_gid=os.getgid())

            def directory(path, create=False):
                if create:
                    path.mkdir(parents=True, exist_ok=True)
                self.assertTrue(path.is_dir())

            with patch.object(setup, 'RUNTIME', root), patch.object(setup, 'CONFIG', root), \
                 patch.object(setup, 'trusted_dir', side_effect=directory), patch.object(setup, 'trusted_file'), \
                 patch.object(setup.subprocess, 'run') as run:
                for driver in ('codex', 'claude', 'agy'):
                    jail, network = setup.paths(driver)
                    for path in (jail, network):
                        path.parent.mkdir(exist_ok=True)
                    args = (driver, driver, binary, '1.2.3', user)
                    setup.integrate_cli(*args, tool_domains=['registry.npmjs.org'])
                    stage = root / 'providers' / driver
                    self.assertEqual(json.loads((stage / 'profile.json').read_text())['driver'], driver)
                    self.assertEqual(json.loads((stage / 'profile.json').read_text())['tool_domains'], ['registry.npmjs.org'])
                    self.assertEqual(json.loads(network.read_text()), {'mode': 'offline'})
                    self.assertTrue((stage / 'account').exists())
                    if driver == 'agy':
                        self.assertEqual((stage / 'account/.runner-keyring').stat().st_mode & 0o777, 0o700)
                    (stage / 'account/session').write_text('synthetic')
                    setup.integrate_cli(*args)
                    self.assertIn('fstype: "proc" rw: true', jail.read_text())
                    self.assertNotIn(str(binary), jail.read_text())
                    self.assertEqual((stage / 'account/session').read_text(), 'synthetic')
                    self.assertIn('/home/provider', jail.read_text())
                    custom = b'{"mode":"cli_gateway_proxy","address":"8.8.8.8","port":3128,"gateway":"https://models.example.net/"}\n'
                    network.write_bytes(custom)
                    with patch('sys.stdout'):
                        setup.integrate_cli(*args, allow_internet=True)
                    self.assertEqual(network.read_bytes(), custom)
                    network.unlink()
                    setup.integrate_cli(*args, allow_internet=True)
                    self.assertEqual(json.loads(network.read_text()), {'mode': 'public_internet'})
                    setup.integrate_cli(*args)
                    self.assertEqual(json.loads(network.read_text()), {'mode': 'public_internet'})
                binary.write_bytes(b'\x7fELFchanged')
                with self.assertRaisesRegex(ValueError, 'binary changed'):
                    setup.integrate_cli(*args)
                setup.integrate_cli(*args, revalidate=True)
                self.assertEqual(json.loads((root / 'providers/agy/profile.json').read_text())['tool_domains'], ['registry.npmjs.org'])
                self.assertEqual((root / 'providers/agy/agy').read_bytes(), binary.read_bytes())
                self.assertEqual((root / 'providers/agy/account/session').read_text(), 'synthetic')
                marker = root / 'providers/agy/account/.runner-keyring'
                marker.rmdir()
                marker.symlink_to(root)
                with self.assertRaises(OSError):
                    setup.integrate_cli(*args)
                marker.unlink()
                marker.mkdir(mode=0o700)
                jail, _ = setup.paths('agy')
                operator_policy = jail.read_bytes() + b'# explicit operator edit\n'
                jail.write_bytes(operator_policy)
                binary.write_bytes(b'\x7fELFchanged-again')
                with self.assertRaisesRegex(ValueError, 'operator jail policy preserved'):
                    setup.integrate_cli(*args, revalidate=True)
                self.assertEqual(jail.read_bytes(), operator_policy)
                self.assertEqual((root / 'providers/agy/agy').read_bytes(), b'\x7fELFchanged')
                binary.write_bytes(b'#!/bin/sh')
                with self.assertRaisesRegex(ValueError, 'ELF'):
                    setup.integrate_cli(*args)
                run.assert_not_called()


if __name__ == '__main__':
    unittest.main()
