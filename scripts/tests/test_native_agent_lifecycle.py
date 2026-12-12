import os
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
SOURCE = (ROOT / 'scripts/install-tako-server.sh').read_text()
CAPABILITIES = SOURCE[SOURCE.index('ensure_privileged_bind_capability() {'):
                      SOURCE.index('\nif is_enabled "$TAKO_RESTART_SERVICE" &&')]
MAINTENANCE = SOURCE.split('cat > "$helper_dir/service" <<\'EOF\'\n', 1)[1].split('\nEOF\n', 1)[0]
DIRECTORY_SETUP = SOURCE[SOURCE.index('socket_dir="$(dirname "$TAKO_SOCKET")"'):
                         SOURCE.index('echo "OK prepared data and socket directories"')]


def retained_layer(home):
    store = home / 'image-store'
    archive = home / 'apps/web/production/archives'
    image = archive / 'v1/images' / ('a' * 64)
    store.mkdir(mode=0o700)
    archive.mkdir(mode=0o700, parents=True)
    image.mkdir(parents=True)
    layer = store / ('b' * 64)
    layer.write_bytes(b'compressed layer')
    layer.chmod(0o600)
    os.link(layer, image / layer.name)
    return layer, archive


class NativeAgentLifecycleTests(unittest.TestCase):
    def test_reinstall_keeps_retained_layers_private_and_linked(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp) / 'tako'
            home.mkdir()
            layer, archive = retained_layer(home)
            before = layer.stat()
            result = subprocess.run(
                ['sh', '-eu'], text=True, capture_output=True, timeout=5,
                input='chown() { printf "%s\\n" "$*"; }\n' + DIRECTORY_SETUP,
                env={**os.environ, 'TAKO_USER': 'tako', 'TAKO_HOME': str(home),
                     'TAKO_SOCKET': f'{tmp}/run/tako.sock'})
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.splitlines(), [f'tako:tako-app {home}', f'tako:tako {tmp}/run'])
            for path in (layer.parent, archive):
                self.assertEqual(path.stat().st_mode & 0o777, 0o700)
            self.assertEqual(layer.stat().st_mode & 0o777, 0o600)
            self.assertEqual(layer.stat().st_ino, before.st_ino)
            self.assertEqual(layer.stat().st_nlink, 2)

    def test_native_binary_gets_no_file_capabilities(self):
        for provider in ('native',):
            for manager in ('systemd', 'none'):
                with self.subTest(provider=provider, manager=manager):
                    result = subprocess.run(['sh', '-eu'], input='''
need_cmd() { return 0; }
setcap() { printf 'setcap %s\\n' "$*"; }
''' + CAPABILITIES + '\nensure_privileged_bind_capability\n',
                        env={**os.environ, 'TAKO_VPN': provider, 'SERVICE_MANAGER': manager,
                             'TAKO_SERVER_CAPABILITIES': 'cap_net_bind_service,cap_setuid,cap_setgid,cap_kill'},
                        text=True, capture_output=True, timeout=5)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual('setcap ' in result.stdout, provider != 'native')

    def maintenance(self, action, provider='native', standby=False, fail_agent=False, reset_state=None,
                    fail_cleanup=False, with_layer=False):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        for directory in ('usr/local/bin', 'usr/local/libexec/tako', 'etc/systemd/system', 'etc/systemd/user',
                          'etc/tako', 'etc/sudoers.d', 'opt/tako', 'run/tako'):
            (root / directory).mkdir(parents=True)
        if with_layer:
            layer, _ = retained_layer(root / 'opt/tako')
            # Observe the number of retained links after the helper exits.
            os.link(layer, root / 'probe')
        (root / 'usr/local/libexec/tako/vpn-provider').write_text(provider + '\n')
        (root / 'usr/local/libexec/tako/install-settings').write_text(
            f'tako\n{root}/opt/tako\n{root}/run/tako/tako.sock\n')
        (root / 'usr/local/bin/tako-server.prev').write_text('previous binary\n')
        (root / 'etc/systemd/system/tako-network-agent.service').write_text('agent\n')
        (root / 'etc/systemd/user/tako-runtime.service').write_text('runtime\n')
        if standby:
            (root / 'etc/systemd/system/tako-server-standby.service').write_text('standby\n')
        script = MAINTENANCE
        if reset_state is not None:
            state = root / 'var/lib/tako-network-helper'
            state.mkdir(parents=True)
            (state / 'state.json').write_text(reset_state)
            (root / 'usr/local/libexec/tako/tako-network-helper.py').write_text(f'''
from contextlib import nullcontext
from pathlib import Path
STATE = Path({str(state)!r})
def directory(path): return nullcontext(path)
def read_file(path, name): return (path / name).read_text()
def operation(args):
    print('withdraw', *args)
    if args[0] == 'foreign': raise ValueError()
''')
        for prefix in ('/usr/local/', '/etc/', '/opt/', '/run/', '/var/lib/'):
            script = script.replace(prefix, str(root) + prefix)
        result = subprocess.run(['sh', '-s', '--', action], input='''
systemctl() { printf 'systemctl %s\\n' "$*"; [ "$FAIL_AGENT:$*" != '1:try-restart tako-network-agent' ]; }
id() { echo 990; }
runuser() { printf 'runuser %s\\n' "$*"; cat >/dev/null; case "$*" in *runtime-ctl*reset) [ "$FAIL_CLEANUP" != 1 ];; esac; }
setcap() { printf 'setcap %s\\n' "$*"; }
rm() { printf 'rm %s\\n' "$*"; command rm "$@"; }
''' + script, text=True, capture_output=True,
            env={**os.environ, 'FAIL_AGENT': '1' if fail_agent else '0',
                 'FAIL_CLEANUP': '1' if fail_cleanup else '0'}, timeout=5)
        return root, result

    def test_proxy_reload_and_restart_do_not_touch_agent(self):
        for action in ('reload', 'restart'):
            with self.subTest(action=action):
                root, result = self.maintenance(action)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.splitlines(), [
                    'systemctl enable tako-server', f'systemctl {action} tako-server'])
                self.assertTrue((root / 'etc/systemd/system/tako-network-agent.service').exists())

    def test_native_rollback_preserves_capability_free_executable(self):
        for provider in ('native',):
            with self.subTest(provider=provider):
                root, result = self.maintenance('rollback', provider)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual((root / 'usr/local/bin/tako-server').read_text(), 'previous binary\n')
                self.assertEqual('setcap ' in result.stdout, provider != 'native')
                self.assertNotIn('systemctl ', result.stdout)

    def test_upgrade_refreshes_installed_companions_without_starting_inactive_services(self):
        for standby in (False, True):
            with self.subTest(standby=standby):
                _, result = self.maintenance('upgrade-companions', standby=standby)
                self.assertEqual(result.returncode, 0, result.stderr)
                expected = ['systemctl try-restart tako-network-agent']
                if standby:
                    expected.append('systemctl try-restart tako-server-standby')
                self.assertEqual(result.stdout.splitlines(), expected)

    def test_upgrade_reports_a_companion_restart_failure(self):
        _, result = self.maintenance('upgrade-companions', fail_agent=True)
        self.assertNotEqual(result.returncode, 0)

    def test_reset_and_implode_clean_detached_apps_before_runtime_and_data(self):
        for action in ('reset', 'implode'):
            with self.subTest(action=action):
                root, result = self.maintenance(action)
                self.assertEqual(result.returncode, 0, result.stderr)
                calls = result.stdout.splitlines()
                cleanup = next(line for line in calls if line.endswith('runtime-ctl reset'))
                self.assertTrue(cleanup.startswith('runuser -u tako -- env '))
                stop = next(line for line in calls if line.endswith('systemctl --user stop tako-runtime.service tako-runtime-network.service tako-runtime-anchor.service'))
                self.assertIn(f'XDG_RUNTIME_DIR={root}/run/user/990', cleanup)
                self.assertIn(f'DBUS_SESSION_BUS_ADDRESS=unix:path={root}/run/user/990/bus', cleanup)
                steps = ['systemctl stop tako-server tako-server-standby', 'systemctl start user@990.service',
                         cleanup, stop, f'rm -rf -- {root}/opt/tako']
                self.assertEqual([line for line in calls if line in steps], steps)

    def test_failed_runtime_cleanup_preserves_runtime_and_data_for_retry(self):
        root, result = self.maintenance('implode', fail_cleanup=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn('systemctl --user stop tako-runtime.service', result.stdout)
        self.assertTrue((root / 'opt/tako').is_dir())
        self.assertTrue((root / 'etc/systemd/user/tako-runtime.service').is_file())

    def test_only_explicit_removal_unlinks_both_copies_of_retained_layer(self):
        for action in ('upgrade-companions', 'rollback', 'reset', 'implode'):
            with self.subTest(action=action):
                root, result = self.maintenance(action, with_layer=True)
                self.assertEqual(result.returncode, 0, result.stderr)
                probe = root / 'probe'
                self.assertEqual(probe.stat().st_nlink, 1 if action in ('reset', 'implode') else 3)
                self.assertEqual(probe.read_bytes(), b'compressed layer')

    def test_implode_stops_and_removes_agent_before_removing_data(self):
        root, result = self.maintenance('implode')
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = result.stdout.splitlines()
        self.assertIn('systemctl disable --now tako-network-agent.service', calls)
        self.assertLess(calls.index('systemctl disable --now tako-network-agent.service'),
                        calls.index('systemctl daemon-reload'))
        self.assertLess(calls.index('systemctl disable --now tako-network-agent.service'),
                        calls.index(f'rm -rf -- {root}/opt/tako'))
        self.assertFalse((root / 'etc/systemd/system/tako-network-agent.service').exists())
        self.assertFalse((root / 'opt/tako').exists())

    def test_reset_withdraws_the_agent_and_deletes_data_but_keeps_tako_installed(self):
        root, result = self.maintenance('reset')
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = result.stdout.splitlines()
        self.assertLess(calls.index('systemctl disable --now tako-network-agent.service'),
                        calls.index(f'rm -rf -- {root}/opt/tako'))
        self.assertNotIn('systemctl daemon-reload', calls)
        self.assertFalse((root / 'opt/tako').exists())
        # Packages, helpers and unit files stay so the machine can be added again.
        self.assertTrue((root / 'etc/systemd/system/tako-network-agent.service').exists())
        self.assertTrue((root / 'usr/local/bin/tako-server.prev').exists())
        self.assertTrue((root / 'usr/local/libexec/tako/install-settings').exists())

    def test_reset_removes_owned_link_even_without_a_node_config(self):
        root, result = self.maintenance('reset', reset_state='{"networks":{"owned":{}}}')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('withdraw owned remove', result.stdout)
        self.assertFalse((root / 'opt/tako').exists())

    def test_reset_stops_before_deleting_data_when_link_ownership_check_fails(self):
        root, result = self.maintenance('reset', reset_state='{"networks":{"foreign":{}}}')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('retry reset', result.stderr)
        self.assertTrue((root / 'opt/tako').is_dir())

    def test_reset_is_allowed_to_the_service_account(self):
        sudoers = SOURCE.split('cat > /etc/sudoers.d/tako <<EOF\n', 1)[1].split('\nEOF\n', 1)[0]
        self.assertIn('$TAKO_SERVER_SERVICE_HELPER reset,', sudoers)


if __name__ == '__main__':
    unittest.main()
