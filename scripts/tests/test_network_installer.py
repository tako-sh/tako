import os
import shutil
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
SOURCE = (ROOT / 'scripts/install-tako-server.sh').read_text()
HOST_KEY = SOURCE[SOURCE.index('ensure_pairing_host_key() ('):SOURCE.index('install_systemd_pairing_units() {')]
NATIVE = HOST_KEY + SOURCE[SOURCE.index('install_native_network() {'):SOURCE.index('install_oci_runtime() {')]
IS_ENABLED = SOURCE[SOURCE.index('is_enabled() {'):SOURCE.index('configure_management_http() {')]


@unittest.skipUnless(shutil.which('ssh-keygen'), 'ssh-keygen is unavailable')
class PairingHostKeyTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.key = Path(temporary.name) / 'host'
        self.public = self.key.with_suffix('.pub')

    def ensure_key(self):
        return subprocess.run(['sh', '-eu', '-c', HOST_KEY + '\numask 077; ensure_pairing_host_key "$1"',
                               'test', str(self.key)], text=True, capture_output=True, timeout=5)

    def test_new_and_recovered_public_keys_allow_the_service_to_read_them(self):
        result = self.ensure_key()
        self.assertEqual(result.returncode, 0, result.stderr)
        private = self.key.read_bytes()
        public = self.public.read_bytes()
        self.assertEqual(self.key.stat().st_mode & 0o777, 0o600)
        self.assertEqual(self.public.stat().st_mode & 0o777, 0o644)
        self.public.unlink()
        result = self.ensure_key()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.public.stat().st_mode & 0o777, 0o644)
        self.assertEqual(self.public.read_bytes().split()[:2], public.split()[:2])
        self.assertEqual(self.key.read_bytes(), private)

    def test_retry_repairs_an_existing_private_mode_public_key(self):
        self.assertEqual(self.ensure_key().returncode, 0)
        private = self.key.read_bytes()
        public = self.public.read_bytes()
        self.public.chmod(0o600)
        with self.public.open('rb') as previous:
            self.assertEqual(self.ensure_key().returncode, 0)
            previous_stat = os.fstat(previous.fileno())
            self.assertNotEqual(self.public.stat().st_ino, previous_stat.st_ino)
            self.assertEqual(previous_stat.st_mode & 0o777, 0o600)
        self.assertEqual(self.public.stat().st_mode & 0o777, 0o644)
        self.assertEqual(self.public.read_bytes().split()[:2], public.split()[:2])
        self.assertEqual(self.key.read_bytes(), private)
        valid = b' '.join(public.split()[:2] + [b'administrator comment']) + b'\n'
        self.public.write_bytes(valid)
        self.assertEqual(self.ensure_key().returncode, 0)
        self.assertEqual(self.public.read_bytes(), valid)

    def test_unsafe_public_key_is_rejected_without_touching_its_target(self):
        self.assertEqual(self.ensure_key().returncode, 0)
        private = self.key.read_bytes()
        self.public.unlink()
        self.public.symlink_to(self.key)
        self.assertNotEqual(self.ensure_key().returncode, 0)
        self.assertEqual(self.key.stat().st_mode & 0o777, 0o600)
        self.assertEqual(self.key.read_bytes(), private)
        self.assertTrue(self.public.is_symlink())

    def test_stale_public_key_is_repaired_to_match_the_current_private_key(self):
        self.assertEqual(self.ensure_key().returncode, 0)
        private = self.key.read_bytes()
        public = self.public.read_bytes().split()[:2]
        other = self.key.with_name('other')
        subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', str(other)], check=True)
        self.public.write_bytes(other.with_suffix('.pub').read_bytes())
        self.assertEqual(self.ensure_key().returncode, 0)
        self.assertEqual(self.public.read_bytes().split()[:2], public)
        self.assertEqual(self.key.read_bytes(), private)

    def test_failed_key_derivation_allows_retry_after_private_key_repair(self):
        self.assertEqual(self.ensure_key().returncode, 0)
        private = self.key.read_bytes()
        self.public.unlink()
        self.key.write_bytes(b'incomplete key')
        self.assertNotEqual(self.ensure_key().returncode, 0)
        self.assertFalse(self.public.exists())
        self.key.write_bytes(private)
        self.assertEqual(self.ensure_key().returncode, 0)
        self.assertTrue(self.public.read_bytes().startswith(b'ssh-ed25519 '))

    def test_existing_public_key_is_preserved_when_its_private_key_is_missing(self):
        self.public.write_bytes(b'preserve this identity')
        self.assertNotEqual(self.ensure_key().returncode, 0)
        self.assertEqual(self.public.read_bytes(), b'preserve this identity')
        self.assertFalse(self.key.exists())


class ImageHostKeyTests(unittest.TestCase):
    def test_offline_package_keys_are_scrubbed_on_failure_and_retry(self):
        block = SOURCE[SOURCE.index('image_generated_keys=""'):SOURCE.index('validate_ssh_pubkey() {')]
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            admin = directory / 'ssh_host_rsa_key'
            admin.write_text('existing administrator key')
            package_key = directory / 'ssh_host_ed25519_key'
            script = IS_ENABLED + block.replace('/etc/ssh', str(directory))
            # Package setup has finished and archive staging is active when the native
            # installer installs openssh-server. Exercise both cleanup registrations.
            script += SOURCE[SOURCE.index('tmp_payload="$(mktemp)"'):SOURCE.index('echo "Downloading tako-server:')]
            script += '\nprintf pkg > "$1"; printf public > "$1.pub"\n'
            for ending, status in [('exit 1', 1), ('kill -TERM $$', 1), ('exit 0', 0)]:
                result = subprocess.run(['sh', '-eu', '-c', script + ending, 'test', str(package_key)],
                    env={**os.environ, 'SERVICE_MANAGER': 'none', 'TAKO_RESTART_SERVICE': '0'},
                    capture_output=True, timeout=5)
                self.assertEqual(result.returncode, status, result.stderr)
                self.assertEqual(admin.read_text(), 'existing administrator key')
                self.assertFalse(package_key.exists())
                self.assertFalse(package_key.with_suffix('.pub').exists())


class NativeInstallerTests(unittest.TestCase):
    def install(self, *, provider='native',
                manager='none', restart='0', prepared=False, agent_fails=False):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        for directory in ('usr/local/libexec/tako', 'etc/ssh/tako-network', 'etc/systemd/system',
                          'var/lib/tako-network-helper', 'opt/tako/networks', 'extract/scripts'):
            (root / directory).mkdir(parents=True)
        (root / 'etc/ssh/sshd_config').write_text('Include /etc/ssh/sshd_config.d/*.conf\n')
        (root / 'extract/tako-network-helper').write_text('#!/bin/sh\n[ "$1" = --setup ]\n')
        if prepared:
            (root / 'opt/tako/native-network.json').write_text('{}\n')
        script = NATIVE
        # Relocate privileged paths; command fakes never alter this machine's services.
        for prefix in ('/usr/local/', '/etc/', '/var/lib/', '/opt/tako/', '/run/sshd'):
            script = script.replace(prefix, str(root) + prefix)
        result = subprocess.run(['sh', '-eu'], input=IS_ENABLED + '''
install() { shift 4; command install "$@"; }
chown() { :; }
id() { printf '1001\\n'; }
systemctl() {
  printf '%s\\n' "$*" >> "$TEST_ROOT/systemctl.log"
  case "$1" in
    is-active) return 1 ;;
    restart) [ "$TEST_AGENT_FAILS" = 0 ] ;;
  esac
}
''' + script + '\ninstall_native_network\n', text=True, capture_output=True, timeout=10,
            env={**os.environ, 'TEST_ROOT': str(root), 'TAKO_VPN': provider,
                 'TAKO_USER': 'tako', 'TAKO_HOME': '/opt/tako', 'SERVICE_MANAGER': manager,
                 'TAKO_RESTART_SERVICE': restart, 'TEST_AGENT_FAILS': '1' if agent_fails else '0',
                 'tmp_extract': str(root / 'extract')})
        return root, result

    def test_bootstrap_installs_verified_helper_and_independent_boot_unit(self):
        root, result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((root / 'usr/local/libexec/tako/tako-network-helper').is_file())
        self.assertNotIn('python', SOURCE)
        unit = (root / 'etc/systemd/system/tako-network@.service').read_text()
        self.assertIn('%i isolate', unit)
        self.assertNotIn('ExecStop', unit)
        self.assertNotIn('PartOf=tako-server', unit)
        service = (root / 'etc/systemd/system/tako-network-helper.service').read_text()
        self.assertIn('tako-network-helper --serve', service)

    def test_agent_unit_owns_its_children_without_proxy_lifetime_or_privileges(self):
        root, result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        unit = (root / 'etc/systemd/system/tako-network-agent.service').read_text()
        self.assertEqual((root / 'etc/systemd/system/tako-network-agent.service').stat().st_mode & 0o777, 0o644)
        for line in ('User=tako', 'Group=tako', 'NoNewPrivileges=true',
                     'CapabilityBoundingSet=CAP_NET_BIND_SERVICE', 'AmbientCapabilities=CAP_NET_BIND_SERVICE', 'UMask=0077',
                     'TimeoutStopSec=120',
                     'KillMode=control-group', 'ProtectSystem=strict',
                     'ReadWritePaths=/opt/tako', 'Type=exec',
                     f'ConditionPathExists={root}/opt/tako/native-network.json',
                     f'ExecStart={root}/usr/local/bin/tako-server --network-agent --data-dir /opt/tako',
                     'Requires=tako-network-helper.socket'):
            self.assertIn(line, unit.splitlines())
        for forbidden in ('CAP_NET_ADMIN', 'CAP_SETUID', 'PartOf=', 'BindsTo=', 'ExecStop=',
                          'Requires=tako-server', 'RuntimeDirectory=tako', 'ExecReload='):
            self.assertNotIn(forbidden, unit)
        self.assertIn('Before=tako-server.service tako-server-standby.service', unit)

    def test_agent_activation_requires_config_and_restart_mode(self):
        for prepared in (False, True):
            for restart in ('0', 'false', '1'):
                with self.subTest(prepared=prepared, restart=restart):
                    root, result = self.install(manager='systemd', restart=restart, prepared=prepared)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    calls = (root / 'systemctl.log').read_text().splitlines()
                    self.assertIn('enable tako-network-agent.service', calls)
                    activation = [call for call in calls if call.startswith(('start ', 'restart '))]
                    expected = ['restart tako-network-agent.service'] if prepared and restart == '1' else []
                    self.assertEqual(activation, expected)
                    self.assertLess(calls.index('enable --now tako-network-helper.socket'),
                                    calls.index('enable tako-network-agent.service'))
                    if expected:
                        self.assertLess(calls.index('enable tako-network-agent.service'), calls.index(expected[0]))

    def test_agent_start_failure_fails_install(self):
        _, result = self.install(manager='systemd', restart='1', prepared=True, agent_fails=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn('OK native network agent installed', result.stdout)

    def test_image_bootstrap_writes_agent_without_activation(self):
        root, result = self.install(manager='none', prepared=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((root / 'etc/systemd/system/tako-network-agent.service').exists())
        self.assertFalse((root / 'systemctl.log').exists())

    @unittest.skipUnless(shutil.which('systemd-analyze'), 'systemd-analyze is unavailable')
    def test_generated_units_pass_offline_systemd_verification(self):
        root, result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        server = root / 'usr/local/bin/tako-server'
        server.parent.mkdir(parents=True)
        server.write_text('#!/bin/sh\nexit 0\n')
        server.chmod(0o755)
        unit_dir = root / 'etc/systemd/system'
        units = sorted(unit_dir.glob('tako-*'))
        result = subprocess.run(['systemd-analyze', 'verify', '--man=no', *map(str, units)],
            env={**os.environ, 'SYSTEMD_UNIT_PATH': f'{unit_dir}:'},
            text=True, capture_output=True, timeout=10)
        if result.returncode and result.stderr.strip() == 'SO_PASSCRED failed: Operation not permitted':
            self.skipTest('sandbox blocks systemd-analyze credential socket setup')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_complete_release_is_required_before_replacing_any_binary(self):
        check = SOURCE[SOURCE.index('verify_runtime_libraries() {'):SOURCE.index('detect_libc() {')]
        check += SOURCE[SOURCE.index('for binary in tako-server'):SOURCE.index('tmp_bin="$tmp_extract/tako-server"')]
        with tempfile.TemporaryDirectory() as tmp:
            server = Path(tmp) / 'tako-server'
            helper = Path(tmp) / 'tako-network-helper'
            def valid(missing=''):
                probe = """
need_cmd() { return 0; }
ldd() { if [ "${1##*/}" = "$mock_missing" ]; then echo 'libexample.so => not found'; fi; }
"""
                return subprocess.run(['sh', '-eu'], input=probe + check, text=True, capture_output=True,
                                      env={**os.environ, 'tmp_extract': tmp, 'mock_missing': missing}).returncode == 0
            server.write_text('server')
            self.assertFalse(valid())
            helper.touch()
            self.assertFalse(valid())
            helper.unlink()
            helper.symlink_to(server)
            self.assertFalse(valid())
            helper.unlink()
            helper.write_text('helper')
            self.assertFalse(valid())
            runtime = Path(tmp) / 'tako-run'
            runtime.symlink_to(server)
            self.assertFalse(valid())
            runtime.unlink()
            runtime.write_text('launcher')
            self.assertTrue(valid())
            self.assertFalse(valid('tako-run'))
            self.assertFalse(valid('tako-server'))
            self.assertFalse(valid('tako-network-helper'))

    def test_unsupported_paths_fail_during_bootstrap(self):
        bootstrap = SOURCE[SOURCE.index('TAKO_USER="'):SOURCE.index('github_auth_header() {')]
        def check(**env):
            return subprocess.run(['sh', '-eu'], input=bootstrap, text=True, capture_output=True,
                                  env=env)
        for env in [{'TAKO_USER': 'custom'}, {'TAKO_HOME': '/srv/tako'}]:
            self.assertEqual(check(**env).returncode, 1)
        for path in ('relative.sock', '/run/tako/bad path', '/run/custom.sock', '/custom.sock',
                     '/var/run/custom.sock', '/run/systemd/custom.sock', '/run/tako/',
                     '/run/tako/.', '/run/tako/..', '/run/tako/../custom.sock',
                     '/run/tako/nested/custom.sock', '/var/run/tako//custom.sock'):
            with self.subTest(path=path):
                result = check(TAKO_SOCKET=path)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("error:", result.stderr)
        for path in ('/run/tako/custom.sock', '/var/run/tako/tako.sock'):
            result = check(TAKO_SOCKET=path)
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_socket_directory_cannot_redirect_ownership_changes(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp) / 'tako'
            directory.symlink_to(tmp)
            bootstrap = SOURCE[SOURCE.index('TAKO_USER="'):SOURCE.index('github_auth_header() {')]
            result = subprocess.run(['sh', '-eu'], input=bootstrap.replace('/run/tako', str(directory)),
                                    text=True, capture_output=True, env={'TAKO_SOCKET': str(directory / 'tako.sock')})
            self.assertEqual(result.returncode, 1)
            self.assertIn('symlink', result.stderr)

    def test_removed_providers_fail_before_installing_dependencies(self):
        for provider in ('netbird', 'tailscale'):
            root, result = self.install(provider=provider, manager='systemd', restart='1', prepared=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('only native Tako networking', result.stderr)
            self.assertNotIn('packages', result.stdout)
            self.assertFalse((root / 'usr/local/libexec/tako/tako-network-helper').exists())
            self.assertFalse((root / 'etc/systemd/system/tako-network-agent.service').exists())
            self.assertFalse((root / 'systemctl.log').exists())

    def test_runtime_cannot_regain_net_admin_after_setuid(self):
        runtime = SOURCE[SOURCE.index('install_systemd_service_unit() {'):]
        for line in runtime.splitlines():
            if line.startswith(('AmbientCapabilities=', 'CapabilityBoundingSet=')):
                self.assertNotIn('NET_ADMIN', line)
                self.assertNotIn('$TAKO_NETWORK_BOUNDING_CAPABILITY', line)
        for line in SOURCE.splitlines():
            if 'NOPASSWD:' in line:
                self.assertNotIn('tako-network-helper', line)
        root, result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        unit = (root / 'etc/systemd/system/tako-network-helper.service').read_text()
        self.assertIn('User=root', unit)
        self.assertIn('CAP_NET_ADMIN', unit)
        self.assertIn(' --serve', unit)
        socket = (root / 'etc/systemd/system/tako-network-helper.socket').read_text()
        self.assertIn('SocketMode=0660', socket)
        self.assertIn('SocketGroup=tako', socket)
        self.assertIn('ListenStream=/run/tako-network-helper.sock', socket)


if __name__ == '__main__':
    unittest.main()
