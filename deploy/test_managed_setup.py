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
                    setup.integrate_cli(*args)
                    stage = root / 'providers' / driver
                    self.assertEqual(json.loads((stage / 'profile.json').read_text())['driver'], driver)
                    self.assertEqual(json.loads(network.read_text()), {'mode': 'offline'})
                    self.assertEqual((stage / 'account').exists(), driver == 'codex')
                    if driver == 'codex':
                        (stage / 'account/session').write_text('synthetic')
                    setup.integrate_cli(*args)
                    self.assertIn('fstype: "proc" rw: true', jail.read_text())
                    self.assertNotIn(str(binary), jail.read_text())
                    if driver == 'codex':
                        self.assertEqual((stage / 'account/session').read_text(), 'synthetic')
                    else:
                        self.assertNotIn('/home/provider', jail.read_text())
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
                binary.write_bytes(b'#!/bin/sh')
                with self.assertRaisesRegex(ValueError, 'ELF'):
                    setup.integrate_cli(*args)
                run.assert_not_called()


if __name__ == '__main__':
    unittest.main()
