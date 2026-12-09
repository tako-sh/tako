import hashlib
import os
import pwd
import shutil
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
SOURCE = (ROOT / 'scripts/install-tako-server.sh').read_text()
HOST_KEY = SOURCE[SOURCE.index('ensure_pairing_host_key() ('):SOURCE.index('install_systemd_pairing_units() {')]
NATIVE = HOST_KEY + SOURCE[SOURCE.index('install_native_network() {'):SOURCE.index('install_sqlite_runtime() {')]
IS_ENABLED = SOURCE[SOURCE.index('is_enabled() {'):SOURCE.index('vpn_functions() {')]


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
    def install(self, *, provider='native', source=True, digest=True, packaged=None, download=False,
                manager='none', restart='0', prepared=False, legacy=False, agent_fails=False):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        for directory in ('usr/local/libexec/tako', 'etc/ssh/tako-network', 'etc/systemd/system',
                          'var/lib/tako-network-helper', 'opt/tako/networks', 'extract/scripts'):
            (root / directory).mkdir(parents=True)
        (root / 'etc/ssh/sshd_config').write_text('Include /etc/ssh/sshd_config.d/*.conf\n')
        payload = b'# local helper fixture\n'
        local = root / 'source.py'
        local.write_bytes(payload)
        if packaged is not None:
            (root / 'extract/scripts/tako-network-helper.py').write_bytes(packaged)
        if prepared:
            (root / 'opt/tako/native-network.json').write_text('{}\n')
        if legacy:
            (root / 'etc/systemd/system/tako-corrosion.service').write_text('old placeholder\n')
        script = NATIVE
        # Relocate privileged paths; command fakes never alter this machine's services.
        for prefix in ('/usr/local/', '/etc/', '/var/lib/', '/opt/tako/'):
            script = script.replace(prefix, str(root) + prefix)
        script = script.replace('[ "$TAKO_USER:$TAKO_HOME" = tako:/opt/tako ]', '[ "$TAKO_USER" = tako ]')
        script = script.replace('/usr/sbin/sshd', 'fake_sshd')
        result = subprocess.run(['sh', '-eu'], input=IS_ENABLED + '''
need_cmd() { case "$1" in apt-get|wg|ip|nft|python3) return 0;; *) return 1;; esac; }
install_pkgs() { printf 'packages %s\\n' "$*"; }
install_native_corrosion() { printf 'install verified corrosion\\n'; }
download_file() { [ "$TEST_DOWNLOAD" = 1 ] || return 1; cp "$TEST_HELPER" "$2"; }
chown() { :; }
python3() { cat >/dev/null; }
id() { printf '1001\\n'; }
systemctl() {
  printf '%s\\n' "$*" >> "$TEST_ROOT/systemctl.log"
  case "$1" in
    is-active) return 1 ;;
    restart) [ "$TEST_AGENT_FAILS" = 0 ] ;;
  esac
}
fake_sshd() {
  [ "$1" != -T ] || printf 'authorizedkeysfile .ssh/authorized_keys /etc/admin-keys/tako %s/etc/ssh/tako-network/authorized_keys\\n' "$TEST_ROOT"
}
''' + script + '\ninstall_native_network\n', text=True, capture_output=True, timeout=10,
            env={**os.environ, 'TEST_ROOT': str(root), 'TAKO_VPN': provider,
                 'TEST_DOWNLOAD': '1' if download else '0',
                 'TEST_HELPER': str(ROOT / 'scripts/tako-network-helper.py'),
                 'TAKO_REPO_OWNER': 'tako-sh', 'TAKO_REPO_NAME': 'tako', 'TAKO_RELEASE_TAG': 'latest',
                 'TAKO_USER': 'tako', 'TAKO_HOME': '/opt/tako', 'SERVICE_MANAGER': manager,
                 'TAKO_RESTART_SERVICE': restart, 'TEST_AGENT_FAILS': '1' if agent_fails else '0',
                 'tmp_extract': str(root / 'extract'),
                 'TAKO_NETWORK_HELPER_SOURCE': str(local) if source else '',
                 'TAKO_NETWORK_HELPER_SHA256': hashlib.sha256(payload).hexdigest() if digest else ''})
        return root, result

    def test_bootstrap_installs_verified_helper_and_independent_boot_unit(self):
        root, result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('packages wireguard-tools iproute2 nftables python3 openssh-server', result.stdout)
        self.assertIn('install verified corrosion', result.stdout)
        self.assertEqual((root / 'usr/local/libexec/tako/tako-network-helper.py').read_text(), '# local helper fixture\n')
        unit = (root / 'etc/systemd/system/tako-network@.service').read_text()
        self.assertIn('%i isolate', unit)
        self.assertNotIn('ExecStop', unit)
        self.assertNotIn('PartOf=tako-server', unit)
        self.assertFalse((root / 'etc/systemd/system/tako-corrosion.service').exists())
        command = (root / 'usr/local/libexec/tako/network-authorized-keys').read_text()
        self.assertIn("sys.argv[1:] != ['tako']", command)
        self.assertIn("network.read_file(fd, 'authorized_keys', private=False)", command)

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

    def test_old_placeholder_is_disabled_and_removed(self):
        root, result = self.install(manager='systemd', legacy=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse((root / 'etc/systemd/system/tako-corrosion.service').exists())
        calls = (root / 'systemctl.log').read_text().splitlines()
        self.assertIn('disable --now tako-corrosion.service', calls)
        self.assertLess(calls.index('disable --now tako-corrosion.service'), calls.index('daemon-reload'))

    def test_image_bootstrap_writes_agent_without_activation(self):
        root, result = self.install(manager='none', prepared=True, legacy=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((root / 'etc/systemd/system/tako-network-agent.service').exists())
        self.assertFalse((root / 'etc/systemd/system/tako-corrosion.service').exists())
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

    def test_bootstrap_accepts_helper_in_verified_archive(self):
        _, result = self.install(source=False, packaged=(ROOT / 'scripts/tako-network-helper.py').read_bytes())
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_packaged_helper_must_match_installers_pin(self):
        root, result = self.install(source=False, packaged=b'# altered release helper\n')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('native helper checksum mismatch', result.stderr)
        self.assertFalse((root / 'usr/local/libexec/tako/tako-network-helper.py').exists())

    def test_default_download_is_pinned_to_this_helper(self):
        root, result = self.install(source=False, download=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((root / 'usr/local/libexec/tako/tako-network-helper.py').read_bytes(),
                         (ROOT / 'scripts/tako-network-helper.py').read_bytes())

    def test_missing_helper_or_unverified_local_source_fails(self):
        for options in ({'source': False}, {'digest': False}):
            with self.subTest(options=options):
                root, result = self.install(**options)
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse((root / 'usr/local/libexec/tako/tako-network-helper').exists())

    def test_removed_providers_fail_before_installing_dependencies(self):
        for provider in ('netbird', 'tailscale'):
            root, result = self.install(provider=provider, manager='systemd', restart='1', prepared=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('only native Tako networking', result.stderr)
            self.assertNotIn('packages', result.stdout)
            self.assertNotIn('install verified corrosion', result.stdout)
            self.assertFalse((root / 'usr/local/libexec/tako/tako-network-helper.py').exists())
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

    def test_installer_refresh_preserves_admin_and_management_keys(self):
        block = SOURCE[SOURCE.index('# Install authorized_keys for SSH'):SOURCE.index('# ── Server config')]
        with tempfile.TemporaryDirectory(dir=ROOT) as tmp:
            root = Path(tmp)
            (root / '.ssh').mkdir()
            admin = root / '.ssh/authorized_keys'
            admin.write_text('ssh-ed25519 existing-admin\n')
            management = root / 'management-authorized-keys'
            management.write_text('ssh-ed25519 existing-management\n')
            script = 'tako_home_dir() { printf "%s\\n" "$TEST_ROOT"; }\nneed_cmd() { command -v "$1" >/dev/null; }\n' + block
            for _ in range(2):
                result = subprocess.run(['sh', '-eu'], input=script, text=True, capture_output=True,
                    env={**os.environ, 'TEST_ROOT': str(root), 'TAKO_USER': pwd.getpwuid(os.getuid()).pw_name,
                         'TAKO_HOME': str(root),
                         'TAKO_SSH_PUBKEY': 'ssh-ed25519 new-admin',
                         'TAKO_MANAGEMENT_AUTH_KEYS': str(management)}, timeout=5)
                self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn('existing-admin', admin.read_text())
            self.assertIn('existing-management', management.read_text())
            self.assertEqual(admin.read_text().count('new-admin'), 1)
            self.assertEqual(management.read_text().count('new-admin'), 1)


if __name__ == '__main__':
    unittest.main()
