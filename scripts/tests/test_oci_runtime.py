"""Exercise installer contracts without creating host users or namespaces."""
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
SOURCE = (ROOT / 'scripts/install-tako-server.sh').read_text()
DEPENDENCIES = SOURCE[SOURCE.index('need_cmd() {'):SOURCE.index('verify_runtime_libraries() {')].replace('/usr/bin/unshare --help', 'unshare --help')


class OciRuntimeTests(unittest.TestCase):
    def test_independent_runtime_units(self):
        def unit(manager, name):
            start = f'cat > /etc/systemd/{manager}/{name}.service <<EOF\n'
            content = SOURCE.split(start, 1)[1].split('\nEOF\n', 1)[0]
            self.assertIn('\n[Service]\n', content)
            self.assertNotIn('ExecStart=', content.split('\n[Service]\n', 1)[0])
            return content

        anchor = unit('user', 'tako-runtime-anchor')
        self.assertIn('--map-auto --map-root-user --mount --propagation private --net', anchor)
        self.assertIn('NoNewPrivileges=no', anchor)
        self.assertIn('Delegate=cpu memory pids cpuset', anchor)
        self.assertIn('DelegateSubgroup=driver', anchor)
        network = unit('user', 'tako-runtime-network')
        self.assertIn('Requires=tako-runtime-anchor.service', network)
        self.assertIn('Environment=TAKO_NETWORK_ANCHOR=tako-runtime-anchor.service', network)
        self.assertIn('Type=notify', network)
        self.assertIn('ExecStart=/usr/local/bin/tako-server runtime-network', network)
        runtime = unit('user', 'tako-runtime')
        self.assertIn('Requires=tako-runtime-network.service', runtime)
        self.assertIn('After=tako-runtime-network.service', runtime)
        self.assertIn('ExecStart=/usr/local/libexec/tako/enter-runtime', runtime)
        self.assertIn('Environment=TAKO_RUNTIME_BINARY=/usr/local/bin/tako-server', runtime)
        self.assertIn('Environment=TAKO_OCI_RUNTIME=tako-run', runtime)
        self.assertNotIn('NSENTER', runtime)
        self.assertIn('ExecStartPost=/usr/local/libexec/tako/check-runtime', runtime)
        ready = unit('system', 'tako-runtime-ready')
        self.assertIn('Requires=user@$tako_uid.service', ready)
        self.assertIn('ExecStart=systemctl --user start tako-runtime.service', ready)
        for service in [network, runtime, ready]:
            self.assertNotIn('PartOf=tako-server', service)
            self.assertIn('Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$tako_uid/bus', service)
        for server in ('tako-server', 'tako-server-standby'):
            service = unit('system', server)
            self.assertIn('Requires=tako-runtime-ready.service', service)
            self.assertIn('KillMode=mixed', service)

    def test_entry_and_job_dispatch_across_rollback(self):
        # Exercise the installed script with the daemon still using the path
        # it received at startup, even after replacing the server binary.
        install = SOURCE[SOURCE.index('  cat > /usr/local/libexec/tako/enter-runtime.new'):
                         SOURCE.index('  cat > /usr/local/libexec/tako/check-runtime')]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            install = install.replace('/usr/local/libexec/tako', tmp).replace('/usr/local/bin', tmp)
            install = install.replace('/usr/bin/nsenter', str(root / 'nsenter'))
            entry = root / 'enter-runtime'
            server = root / 'tako-server'
            runtime = root / 'tako-oci'
            runtime.mkdir()
            (runtime / 'owner.pid').write_text('123\n')

            def executable(path, script):
                path.write_text('#!/bin/sh\nset -eu\n' + script + '\n')
                path.chmod(0o755)

            def invoke(*args, probe=0, result=0):
                run = subprocess.run([entry, *args], text=True, capture_output=True,
                                     env={'PROBE': str(probe), 'RESULT': str(result),
                                          'PATH': f'{tmp}:/usr/bin:/bin', 'XDG_RUNTIME_DIR': tmp},
                                     timeout=5)
                self.assertEqual(run.returncode, result, run.stderr)
                return run.stdout.splitlines()

            executable(server, r"""
if [ "${2:-}" = --probe ]; then exit "$PROBE"; fi
if [ "$1" = runtime-enter ]; then echo "${TAKO_RUNTIME_LAUNCHER:-direct}"; fi
printf '%s\n' "$@"
exit "$RESULT"
""")
            executable(root / 'nsenter', r"""printf '%s\n' nsenter "$@" """)
            subprocess.run(['sh', '-eu'], input=install, text=True, check=True, timeout=5)
            self.assertEqual(invoke(), ['direct', 'runtime-enter'])

            (root / 'tako-server.prev').touch()
            self.assertEqual(invoke(), [str(entry), 'runtime-enter'])
            self.assertEqual(invoke(result=1), [str(entry), 'runtime-enter'])
            self.assertEqual(invoke(probe=127, result=127), [])
            command = ['/bin/sh', '-ec', 'exec "$@"', 'tako-job', 'a b', '$variable']
            job = ['runtime-exec', '123', *command]
            self.assertEqual(invoke(*job, result=2), job)

            executable(server, 'exit 2')  # Old clap parser rejects the new mode.
            executable(root / 'id', 'case "$1" in -u) echo 990 ;; -Gn) echo tako ;; esac')
            executable(root / 'stat', 'echo 990')
            executable(root / 'readlink', 'echo "$1"')
            flags = ['--target', '123', '--user', '--net', '--mount', '--preserve-credentials', '--']
            self.assertEqual(invoke(), ['nsenter', *flags, str(server), 'runtime'])
            self.assertEqual(invoke(*job), ['nsenter', *flags, *command])
            (root / 'userns').mkdir()
            executable(root / 'userns/nsenter', r"""printf '%s\n' confined "$@" """)
            self.assertEqual(invoke(*job), ['confined', *flags, *command])

            # A stale job cannot follow a replacement owner. Both entry modes
            # must fail before nsenter if the required group is missing.
            self.assertEqual(invoke('runtime-exec', '124', *command, result=1), [])
            (root / 'install-settings').touch()
            self.assertEqual(invoke(result=1), [])
            self.assertEqual(invoke(*job, result=1), [])

    def test_no_implicit_legacy_migration(self):
        start = SOURCE.index('# An old installation')
        guard = SOURCE[start:SOURCE.index('if [ -z "$TAKO_VPN" ]', start)]
        with tempfile.TemporaryDirectory() as tmp:
            unit = Path(tmp) / 'tako-podman-runtime.service'
            unit.write_text('legacy')
            result = subprocess.run(['sh', '-eu'], text=True, capture_output=True,
                                    input=guard.replace('/etc/systemd/system', tmp))
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('named volumes', result.stderr)
            self.assertEqual(unit.read_text(), 'legacy')
        self.assertLess(start, SOURCE.index('install -m 0755 "$tmp_bin"'))

    def test_registry_setting_survives_refresh_and_protects_retained_releases(self):
        with tempfile.TemporaryDirectory() as tmp:
            script = DEPENDENCIES.replace('/usr/local/libexec/tako/', tmp + '/').replace('apt-get', 'aptget')
            script += """
SERVICE_MANAGER=none
need_cmd() { [ "$1" != /usr/bin/skopeo ]; }
aptget() { :; }
oci_network_program() { echo "$1"; }
netavark() { echo "netavark 1.16.1"; }
unshare() { echo --map-auto; }
install_oci_runtime
"""
            def run(**env):
                return subprocess.run(['sh', '-eu'], input=script, text=True, capture_output=True,
                                      env={'TAKO_HOME': tmp, **env}, timeout=5)
            (Path(tmp) / 'apps').mkdir()
            self.assertIn('fresh upload-only', run(TAKO_REGISTRY_PULLS='0').stderr)
            self.assertIn('must be 0 or 1', run(TAKO_REGISTRY_PULLS='bad').stderr)
            (Path(tmp) / 'registry-pulls').write_text('0\n')
            result = run()
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn('/usr/bin/skopeo', run(TAKO_REGISTRY_PULLS='1').stderr)

    def test_absolute_dependency_requires_an_executable_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'bwrap'
            path.touch()
            result = subprocess.run(['sh', '-eu'], input=DEPENDENCIES + """
if need_cmd "$root" || need_cmd "$root/bwrap"; then exit 1; fi
chmod +x "$root/bwrap"
need_cmd "$root/bwrap"
""", env={'root': tmp}, text=True, capture_output=True, timeout=5)
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_install_minimal_dependencies(self):
        for manager, mapping, routes in [('aptget', 'uidmap', 'iproute2'), ('dnf', 'shadow-utils', 'iproute')]:
            with self.subTest(manager=manager):
                script = DEPENDENCIES.replace('apt-get', 'aptget').replace('/usr/lib/systemd/user/dbus.socket', '/dev/null') + """
SERVICE_MANAGER=none
installed=no
TAKO_HOME=/nonexistent
need_cmd() {
  case "$1" in aptget|dnf|yum|pacman) [ "$1" = "$manager" ];; *) [ "$installed" = yes ];; esac
}
aptget() { printf '%s\\n' "$@"; installed=yes; }
dnf() { printf '%s\\n' "$@"; installed=yes; }
oci_network_program() { [ "$installed" = yes ] && echo "$1"; }
netavark() { echo "netavark ${NETAVARK_VERSION:-1.16.1}"; }
unshare() { echo --map-auto; }
install_server_dependencies
# Refreshing a provisioned host must not run another package transaction.
install_server_dependencies
"""
                result = subprocess.run(['sh', '-eu'], input=script, text=True, capture_output=True,
                                        env={'manager': manager}, timeout=5)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.splitlines().count('install'), 1)
                packages = set(result.stdout.splitlines())
                self.assertLessEqual({'crun', 'slirp4netns', 'bubblewrap', 'skopeo', 'util-linux', mapping,
                                      'wireguard-tools', routes, 'nftables', 'openssh-server',
                                      'sudo', 'tar', 'zstd', 'coreutils', 'curl', 'openssl'},
                                     packages)
                self.assertTrue(packages.isdisjoint({'docker', 'podman', 'docker-compose'}))
                result = subprocess.run(['sh', '-eu'], input=script, text=True, capture_output=True,
                                        env={'manager': manager, 'TAKO_REGISTRY_PULLS': '0'}, timeout=5)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertNotIn('skopeo', result.stdout.splitlines())
                for version in ('1.9.9', 'invalid', '1.10.0', '2.1.0'):
                    result = subprocess.run(['sh', '-eu'], input=script, text=True, capture_output=True,
                                            env={'manager': manager, 'NETAVARK_VERSION': version}, timeout=5)
                    self.assertEqual(result.returncode == 0, version in ('1.10.0', '2.1.0'))

    def test_umoci_rejects_replaced_or_wrong_architecture_executable(self):
        with tempfile.TemporaryDirectory() as tmp:
            source, target = Path(tmp) / 'source', Path(tmp) / 'installed'
            source.write_text('bad executable')
            target.write_text('old executable')
            for arch in ['x86_64', 'aarch64', 'mips']:
                result = subprocess.run(['sh', '-eu', '-s', '--', arch, str(source), str(target)],
                                        input=DEPENDENCIES + '\ninstall_umoci "$@"\n',
                                        capture_output=True, text=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(target.read_text(), 'old executable')

    def test_fails_on_missing_subordinate_ranges_without_rewriting(self):
        with tempfile.TemporaryDirectory() as tmp:
            script = DEPENDENCIES.replace('/etc/sub', tmp + '/sub') + '''
id() { echo 990; }
TAKO_USER=tako
verify_oci_subids
'''
            (Path(tmp) / 'subuid').write_text('tako:100000:65536\n')
            for count in (0, 65535, 65536):
                contents = f'other:100000:65536\n990:165536:{count}\n'
                path = Path(tmp) / 'subgid'
                path.write_text(contents)
                result = subprocess.run(['sh', '-eu'], input=script, text=True, capture_output=True, timeout=5)
                self.assertEqual(result.returncode == 0, count == 65536)
                self.assertEqual(path.read_text(), contents)
