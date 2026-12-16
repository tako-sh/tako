import os
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
SOURCE = (ROOT / 'scripts/install-tako-server.sh').read_text()
MAINTENANCE = SOURCE.split('cat > "$helper_dir/service.new" <<\'EOF\'\n', 1)[1].split('\nEOF\n', 1)[0]
DIRECTORY_SETUP = SOURCE[SOURCE.index('mkdir -p "$TAKO_HOME" "$socket_dir"'):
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
                     'socket_dir': f'{tmp}/run/tako'})
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.splitlines(), [f'tako:tako-app {home}', f'tako:tako {tmp}/run/tako'])
            for path in (layer.parent, archive):
                self.assertEqual(path.stat().st_mode & 0o777, 0o700)
            self.assertEqual(layer.stat().st_mode & 0o777, 0o600)
            self.assertEqual(layer.stat().st_ino, before.st_ino)
            self.assertEqual(layer.stat().st_nlink, 2)

    def test_native_binary_gets_no_file_capabilities(self):
        self.assertNotIn('setcap ', SOURCE)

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
            helper = root / 'usr/local/libexec/tako/tako-network-helper'
            helper.write_text(f'''#!/bin/sh
[ "$1" = --reset ] || exit 1
echo 'withdraw network'
! grep -q foreign "{state}/state.json"
''')
            helper.chmod(0o755)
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

    def test_refresh_restarts_only_an_incompatible_active_controller(self):
        script = MAINTENANCE.replace('[ -S "$runtime_dir/bus" ]', 'true')
        for active, compatible, fail_restart in [(0, 0, 0), (1, 1, 0), (1, 0, 0), (1, 0, 1)]:
            with self.subTest(active=active, compatible=compatible, fail_restart=fail_restart):
                fake = """
id() { echo 990; }
runuser() {
  case "$*" in
    *is-active*) [ "$ACTIVE" = 1 ];;
    *runtime-ctl*) [ "$COMPATIBLE" = 1 ];;
    *restart*) echo "$*"; [ "$FAIL" = 0 ] || return 1; COMPATIBLE=1;;
  esac
}
"""
                result = subprocess.run(['sh', '-s', '--', 'sync-runtime'], input=fake + script,
                                        text=True, capture_output=True, timeout=5,
                                        env={'ACTIVE':str(active),'COMPATIBLE':str(compatible),
                                             'FAIL':str(fail_restart)})
                self.assertEqual(result.returncode == 0, not fail_restart, result.stderr)
                self.assertEqual('restart tako-runtime.service' in result.stdout,
                                 bool(active and not compatible))
                self.assertNotIn('tako-runtime-anchor', result.stdout)
                self.assertNotIn('tako-runtime-network', result.stdout)

    def test_previous_refresh_can_undo_an_early_install_failure(self):
        # A pre-upgrade refresh helper invokes whichever service script is
        # installed when the installer exits, even if the server copy fails.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tools = root / 'usr/local/libexec/tako'
            tools.mkdir(parents=True)
            binary = root / 'usr/local/bin/tako-server'
            binary.parent.mkdir(parents=True)
            binary.write_text('old')
            binary.with_suffix('.prev').write_text('old')
            (tools / 'umoci').write_text('old')
            (tools / 'service').write_text('cp usr/local/bin/tako-server.prev usr/local/bin/tako-server\n')
            (root / 'service.new').write_text(MAINTENANCE.replace('/usr/local/', tmp + '/usr/local/')
                .replace('tar -C / ', 'tar -C ' + tmp + ' ').replace('/run/user/', tmp + '/run/user/'))
            work = SOURCE[SOURCE.index('tmp_bin="$tmp_extract/tako-server"'):
                          SOURCE.index('mkdir -p "$TAKO_HOME" "$socket_dir"')]
            work = work.replace('cd /', 'cd ' + tmp).replace('/usr/local/', tmp + '/usr/local/')
            fake = """
SERVICE_MANAGER=systemd
TAKO_USER=tako
tmp_extract=.
arch=x86_64
id() { echo 990; }
getent() { :; }
usermod() { :; }
verify_oci_subids() { :; }
systemctl() { [ "$1" != is-active ]; }
install_upgrade_helpers() { cp service.new usr/local/libexec/tako/service; }
install_umoci() { echo new > "$3"; }
need_cmd() { return 1; }
install() { echo 'simulated failure copying server' >&2; return 1; }
"""
            result = subprocess.run(['sh', '-eu'], input=fake + work, cwd=root, text=True,
                                    capture_output=True, timeout=5)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('simulated failure copying server', result.stderr)
            self.assertEqual((tools / 'umoci').read_text().strip(), 'new')
            rollback = 'id() { echo 990; }\nsystemctl() { :; }\n' + (tools / 'service').read_text()
            subprocess.run(['sh', '-s', '--', 'rollback'], input=rollback, cwd=root,
                           check=True, text=True, timeout=5)
            self.assertEqual((tools / 'umoci').read_text(), 'old')
            self.assertEqual(binary.read_text(), 'old')
            self.assertFalse((tools / 'upgrade.prev.tar').exists())

    def test_runtime_failure_still_recovers_all_active_companions(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / 'usr/local/bin/tako-server'
            binary.parent.mkdir(parents=True)
            binary.with_suffix('.prev').write_text('old')
            backup = root / 'usr/local/libexec/tako/upgrade.prev.tar'
            backup.parent.mkdir(parents=True)
            script = MAINTENANCE.replace('/usr/local/', tmp + '/usr/local/').replace('tar -C / ', 'tar -C ' + tmp + ' ')
            script = script.replace('[ -S "$runtime_dir/bus" ]', '[ "$failure" != bus ]')
            fake = """
id() { echo 990; }
systemctl() {
  echo "$*" >> calls
  case "$1" in
    is-active) [ "$3" = tako-network-helper.service ];;
  esac
}
runuser() {
  case "$*" in
    *is-active*) return 1;;
    *'restart tako-runtime.service') [ "$failure" != restart ];;
    *runtime-ctl*) [ "$failure" != readiness ];;
  esac
}
"""
            for failure in ('bus', 'restart', 'readiness'):
                with self.subTest(failure=failure):
                    subprocess.run(['tar', '-cf', backup, '--files-from', '/dev/null'], check=True)
                    active = Path(str(backup) + '.active')
                    active.write_text('tako-runtime\ntako-network-helper\ntako-network-agent\ntako-server-standby\n')
                    (root / 'calls').write_text('')
                    result = subprocess.run(['sh', '-s', '--', 'rollback'], input=fake + script,
                                            cwd=root, env={'failure': failure}, text=True,
                                            capture_output=True, timeout=5)
                    self.assertNotEqual(result.returncode, 0)
                    calls = (root / 'calls').read_text().splitlines()
                    self.assertIn('try-restart tako-network-helper.service', calls)
                    self.assertIn('start tako-network-agent.service', calls)
                    self.assertIn('start tako-server-standby.service', calls)
                    self.assertFalse(backup.exists())
                    self.assertFalse(active.exists())

    def test_first_runtime_upgrade_keeps_legacy_bundles_until_commit(self):
        for action in ('rollback', 'cleanup-upgrade'):
            with self.subTest(action=action), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                binary = root / 'usr/local/bin/tako-server'
                binary.parent.mkdir(parents=True)
                binary.with_suffix('.prev').write_text('old')
                helper = binary.with_name('tako-run')
                marker = root / 'usr/local/libexec/tako/upgrade.prev.crun'
                marker.parent.mkdir(parents=True)
                (marker.parent / 'enter-runtime').write_text('old')
                backup = SOURCE[SOURCE.index('# The previous refresh helper'):SOURCE.index('install_umoci "$arch"')]
                backup = backup.replace('cd /', 'cd ' + tmp).replace('/usr/local/bin/', tmp + '/usr/local/bin/')
                subprocess.run(['sh', '-eu'], cwd=root, input='systemctl() { return 1; }\n' + backup,
                               text=True, check=True, env={'SERVICE_MANAGER': 'systemd'})
                self.assertTrue(marker.exists())
                binary.write_text('new')
                helper.write_text('launcher')
                script = MAINTENANCE.replace('/usr/local/', tmp + '/usr/local/')
                script = script.replace('tar -C / ', 'tar -C ' + tmp + ' ').replace('/run/user/', tmp + '/run/user/')
                subprocess.run(['sh', '-s', '--', action], cwd=root, input='systemctl() { :; }\nid() { echo 990; }\n' + script,
                               text=True, check=True, timeout=5)
                self.assertFalse(marker.exists())
                self.assertEqual(helper.exists(), action == 'cleanup-upgrade')
                self.assertEqual(binary.read_text(), 'old' if action == 'rollback' else 'new')

    def test_rollback_restores_matching_companions_and_units(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / 'usr/local/bin/tako-server'
            binary.parent.mkdir(parents=True)
            binary.with_suffix('.prev').write_text('old')
            paths = ['usr/local/bin/tako-run', 'usr/local/libexec/tako/tako-network-helper',
                     'usr/local/libexec/tako/enter-runtime', 'usr/local/libexec/tako/umoci',
                     'etc/systemd/system/tako-network-agent.service',
                     'etc/systemd/system/tako-server-standby.service',
                     'etc/systemd/user/tako-runtime.service', 'etc/systemd/system/tako-server.service']
            for path in paths:
                (root / path).parent.mkdir(parents=True, exist_ok=True)
                (root / path).write_text('old')
            old = SOURCE[SOURCE.index('# The previous refresh helper'):SOURCE.index('install_umoci "$arch"')]
            old = old.replace('cd /', 'cd ' + tmp).replace('/usr/local/bin/', tmp + '/usr/local/bin/')
            # A failed try-restart leaves the agent down. A second try-restart
            # alone then succeeds without actually starting it.
            fake = """
id() { echo 990; }
systemctl() {
  unit="${3:-${2:-}}"
  unit="${unit%.service}"
  case "$1" in
    is-active) test -e "$unit";;
    try-restart|restart|start)
      if [ "$1" = try-restart ] && [ ! -e "$unit" ]; then return 0; fi
      rm -f "$unit"
      test "$(cat usr/local/bin/tako-server)" = old || return 1
      touch "$unit";;
  esac
}
"""
            agent = root / 'tako-network-agent'
            agent.touch()
            subprocess.run(['sh', '-eu'], cwd=root, input=fake + old, text=True, check=True,
                           env={'SERVICE_MANAGER': 'systemd'})
            for path in paths:
                (root / path).write_text('new')
            binary.write_text('new')
            script = MAINTENANCE.replace('/usr/local/', tmp + '/usr/local/').replace('tar -C / ', 'tar -C ' + tmp + ' ')
            script = script.replace('/run/user/', tmp + '/run/user/').replace('/etc/', tmp + '/etc/')
            def run(action):
                return subprocess.run(['sh', '-s', '--', action], cwd=root, input=fake + script,
                                      capture_output=True, text=True, timeout=5)

            self.assertNotEqual(run('upgrade-companions').returncode, 0)
            self.assertFalse(agent.exists())
            run('rollback').check_returncode()
            run('upgrade-companions').check_returncode()
            self.assertTrue(agent.exists())
            self.assertFalse((root / 'tako-server-standby').exists())
            self.assertEqual(binary.read_text(), 'old')
            for path in paths:
                self.assertEqual((root / path).read_text(), 'old')

    def test_rollback_recovers_a_controller_that_failed_to_restart(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / 'usr/local/bin/tako-server'
            binary.parent.mkdir(parents=True)
            binary.write_text('new')
            binary.with_suffix('.prev').write_text('old')
            backup = root / 'usr/local/libexec/tako/upgrade.prev.tar'
            backup.parent.mkdir(parents=True)
            subprocess.run(['tar', '-cf', backup, '--files-from', '/dev/null'], check=True)
            script = MAINTENANCE.replace('/usr/local/', tmp + '/usr/local/')
            script = script.replace('tar -C / ', 'tar -C ' + tmp + ' ')
            script = script.replace('[ -S "$runtime_dir/bus" ]', 'true')
            fake = """
systemctl() { :; }
id() { echo 990; }
runuser() {
  case "$*" in
    *is-active*) test -e active;;
    *runtime-ctl*) test -e active && test "$(cat usr/local/bin/tako-server)" = old;;
    *'restart tako-runtime.service')
      rm -f active
      test "$(cat usr/local/bin/tako-server)" = old || return 1
      touch active;;
  esac
}
"""
            def run(action):
                return subprocess.run(['sh', '-s', '--', action], cwd=root, input=fake + script,
                                      capture_output=True, text=True, timeout=5)

            active = root / 'active'
            active.touch()
            self.assertNotEqual(run('sync-runtime').returncode, 0)
            self.assertFalse(active.exists())
            rollback = run('rollback')
            self.assertEqual(rollback.returncode, 0, rollback.stderr)
            self.assertEqual(binary.read_text(), 'old')
            self.assertTrue(active.exists())
            self.assertFalse(backup.exists())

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
        self.assertIn('withdraw network', result.stdout)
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
