"""Validate installer checks without touching a host engine or system user."""
import grp
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
SOURCE = (ROOT / 'scripts/install-tako-server.sh').read_text()
DEPENDENCIES = SOURCE[SOURCE.index('install_podman_runtime() {'):SOURCE.index('missing_runtime_libraries() {')]
START = SOURCE.index('#!/usr/bin/python3 -I\nimport grp\n')
CHECK = SOURCE[START:SOURCE.index('\nPY\n', START)]


class PodmanRuntimeTests(unittest.TestCase):
    def test_install_minimal_apt_dependencies_and_reject_unsupported_engines(self):
        for major, distro, version, helper in (
            (4, 'ubuntu', '24.04', 'passt'),
            (5, 'ubuntu', '26.04', 'slirp4netns'),
            (5, 'ubuntu', '24.04', 'passt'),
            (6, 'debian', '13', 'passt'),
        ):
            with self.subTest(major=major, distro=distro, version=version), tempfile.TemporaryDirectory() as tmp:
                os_release = Path(tmp) / 'os-release'
                os_release.write_text(f'ID={distro}\nVERSION_ID="{version}"\n')
                script = DEPENDENCIES.replace('/etc/os-release', str(os_release)) + """
SERVICE_MANAGER=systemd
installed=no
need_cmd() { [ "$1" = apt-get ] || [ "$installed" = yes ]; }
install_pkgs() { printf '%s\\n' "$@"; installed=yes; }
podman() { echo "podman version $major.0.1"; }
install_podman_runtime
"""
                result = subprocess.run(['sh', '-eu'], input=script, text=True, capture_output=True,
                                        env={'major': str(major)}, timeout=5)
                self.assertEqual(result.returncode == 0, major >= 5)
                self.assertLessEqual({'podman', 'crun', helper, 'uidmap'}, set(result.stdout.splitlines()))

    def test_only_the_affected_service_account_gets_a_network_helper_default(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            os_release = root / 'os-release'
            conf = root / 'containers.rootless.conf.d/990/60-tako-network.conf'
            script = DEPENDENCIES.replace('/etc/os-release', str(os_release)) + """
configure_podman_network "$1"
"""

            def install():
                return subprocess.run(['sh', '-eu', '-s', '--', str(conf.parent)],
                                      input=script, text=True, capture_output=True, timeout=5)

            os_release.write_text('ID=debian\nVERSION_ID="13"\n')
            self.assertEqual(install().returncode, 0)
            self.assertFalse(conf.exists())
            os_release.write_text('ID=ubuntu\nVERSION_ID="26.04"\n')
            for _ in range(2):
                result = install()
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(conf.read_text(), '# Managed by Tako\n[network]\ndefault_rootless_network_cmd = "slirp4netns"\n')
                self.assertEqual(list(root.rglob('*.conf')), [conf])
            conf.write_text('administrator changes')
            self.assertNotEqual(install().returncode, 0)
            self.assertEqual(conf.read_text(), 'administrator changes')
            conf.unlink()
            conf.symlink_to(os_release)
            self.assertNotEqual(install().returncode, 0)
            self.assertTrue(conf.is_symlink())
            self.assertEqual(os_release.read_text(), 'ID=ubuntu\nVERSION_ID="26.04"\n')

    def test_fails_on_missing_subordinate_ranges_without_rewriting(self):
        with tempfile.TemporaryDirectory() as tmp:
            script = DEPENDENCIES.replace('/etc/sub', tmp + '/sub') + '''
id() { echo 990; }
TAKO_USER=tako
verify_podman_subids
'''
            (Path(tmp) / 'subuid').write_text('tako:100000:65536\n')
            for count in (0, 65535, 65536):
                contents = f'other:100000:65536\n990:165536:{count}\n'
                path = Path(tmp) / 'subgid'
                path.write_text(contents)
                result = subprocess.run(['sh', '-eu'], input=script, text=True, capture_output=True, timeout=5)
                self.assertEqual(result.returncode == 0, count == 65536)
                self.assertEqual(path.read_text(), contents)

    @patch('grp.getgrnam', return_value=grp.struct_group(('tako-app', '', 123, [])))
    @patch('os.getgroups', return_value=[123])
    @patch('subprocess.check_output')
    def test_runtime_service_verifies_engine_as_the_service_account(self, output, groups, lookup):
        host = {'security': {'rootless': True}, 'networkBackend': 'netavark',
                'networkBackendInfo': {'dns': {'path': '/usr/lib/podman/aardvark-dns'}},
                'ociRuntime': {'name': 'crun'}, 'cgroupVersion': 'v2', 'cgroupManager': 'systemd'}
        output.return_value = json.dumps({'host': host})
        exec(CHECK, {})
        output.assert_called_once_with(['podman', '--runtime=crun', 'info', '--format=json'])
        for key in host:
            with self.subTest(key=key):
                output.return_value = json.dumps({'host': {k: v for k, v in host.items() if k != key}})
                with self.assertRaises(SystemExit):
                    exec(CHECK, {})
        groups.return_value = []
        output.return_value = json.dumps({'host': host})
        with self.assertRaises(SystemExit):
            exec(CHECK, {})
