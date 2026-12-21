#!/usr/bin/env python3
"""Offline host-setup policy and command tests. Never mutate the real host."""
import pathlib
import subprocess
import sys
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

    def test_plan_never_calls_mutating_functions(self):
        with patch.object(setup, 'apply') as apply, patch.object(setup, 'inspect') as inspect:
            self.assertEqual(setup.main(['plan']), 0)
        apply.assert_not_called()
        inspect.assert_not_called()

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


if __name__ == '__main__':
    unittest.main()
