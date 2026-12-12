"""Validate installer checks without touching a host engine or system user."""
import grp
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import call, patch

ROOT = Path(__file__).resolve().parents[2]
SOURCE = (ROOT / 'scripts/install-tako-server.sh').read_text()
DEPENDENCIES = SOURCE[SOURCE.index('install_podman_runtime() {'):SOURCE.index('missing_runtime_libraries() {')]
START = SOURCE.index('#!/usr/bin/python3 -I\nimport grp\n')
CHECK = SOURCE[START:SOURCE.index('\nPY\n', START)]
RESET = SOURCE.split("<<'RESET_PODMAN'\n", 1)[1].split('\nRESET_PODMAN\n', 1)[0]


class PodmanRuntimeTests(unittest.TestCase):
    def test_primary_and_standby_use_independent_user_scopes(self):
        def unit(name):
            start = f'cat > /etc/systemd/system/{name}.service <<EOF\n'
            return SOURCE.split(start, 1)[1].split('\nEOF\n', 1)[0]

        runtime = unit('tako-podman-runtime')
        self.assertIn('Requires=user@$tako_uid.service', runtime)
        self.assertIn('RemainAfterExit=yes', runtime)
        self.assertIn('ExecStartPre=systemd-run --user --scope --quiet --collect -- /usr/bin/true', runtime)
        self.assertNotIn('PartOf=tako-server', runtime)
        for server in ('tako-server', 'tako-server-standby'):
            service = unit(server)
            self.assertIn('Requires=tako-podman-runtime.service', service)
            self.assertIn('Environment=TAKO_PODMAN_USER_SCOPE=1', service)
            self.assertIn('Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$tako_uid/bus', service)
            self.assertIn('Delegate=yes', service)
            self.assertIn('KillMode=mixed', service)

    @patch('subprocess.check_output')
    def test_reset_cleans_only_owned_containers_secrets_and_networks(self, output):
        secrets = [
            {'ID': 'own', 'Spec': {'Labels': {'sh.tako.managed': 'true'}}},
            {'ID': 'other', 'Spec': {'Labels': {'sh.tako.managed': 'false'}}},
            {'ID': 'unlabeled', 'Spec': {'Name': 'tako-app'}},
        ]
        output.side_effect = ['live\nstopped\n', '', 'own\nother\nunlabeled\n', json.dumps(secrets), '', '', '']
        exec(RESET, {})
        self.assertEqual(output.call_args_list, [
            call(['podman', 'ps', '--all', '--quiet', '--no-trunc', '--filter=label=sh.tako.managed=true'], text=True),
            call(['podman', 'container', 'rm', '--force', '--ignore', '--', 'live', 'stopped'], text=True),
            call(['podman', 'secret', 'ls', '--quiet'], text=True),
            call(['podman', 'secret', 'inspect', '--', 'own', 'other', 'unlabeled'], text=True),
            call(['podman', 'secret', 'rm', '--ignore', '--', 'own'], text=True),
            call(['podman', 'network', 'prune', '--force', '--filter=label=sh.tako.network'], text=True),
            call(['podman', 'network', 'prune', '--force', '--filter=label=sh.tako.compose.project'], text=True),
        ])

    @patch('subprocess.check_output', return_value='')
    def test_reset_with_empty_runtime_issues_no_remove_commands(self, output):
        exec(RESET, {})
        self.assertEqual([args[0][1] for args, _ in output.call_args_list], ['ps', 'secret', 'network', 'network'])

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
