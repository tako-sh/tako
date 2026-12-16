import os
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
SOURCE = (ROOT / "scripts/install-tako-server.sh").read_text()
IS_ENABLED = SOURCE[
    SOURCE.index("is_enabled() {") : SOURCE.index("configure_management_http() {")
]
SERVICE_SETUP = SOURCE[
    SOURCE.rindex('\nif [ "$SERVICE_MANAGER" = "systemd" ]; then\n') :
    SOURCE.index('\necho "OK installed tako-server"')
].replace('/usr/local/libexec/tako/service', '"$TAKO_HOME/service"')


class ServerServiceTests(unittest.TestCase):
    def run_setup(self, *, active=False, restart=True, enable_fails=False, manager="systemd",
                  enrolled=True, handoff=False, runtime_fails=False):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "service").write_text(
                'test "$*" = sync-runtime && test "$TEST_RUNTIME_FAILS" = 0\n'
            )
            if enrolled:
                (Path(tmp) / "native-network.json").touch()
            log = Path(tmp) / "systemctl.log"
            result = subprocess.run(
                ["sh", "-eu"],
                input=IS_ENABLED + """
can_handoff_pairing_token() { [ -n "$TAKO_PAIRING_TOKEN_FILE" ]; }
issue_pairing_token() { printf 'issued\\n' >> "$TEST_SYSTEMCTL_LOG"; }
systemctl() {
  printf '%s\\n' "$*" >> "$TEST_SYSTEMCTL_LOG"
  case "$1" in
    is-active) [ "$TEST_SERVICE_ACTIVE" = 1 ] ;;
    enable)
      if [ "$TEST_ENABLE_FAILS" = 1 ]; then
        echo 'Failed to enable unit' >&2
        return 1
      fi
      ;;
    start|restart) TEST_SERVICE_ACTIVE=1 ;;
  esac
}
""" + SERVICE_SETUP,
                env={
                    **os.environ,
                    "SERVICE_MANAGER": manager,
                    "TAKO_HOME": tmp,
                    "TAKO_PAIRING_TOKEN_FILE": str(Path(tmp) / "token") if handoff else "",
                    "TAKO_RESTART_SERVICE": "1" if restart else "0",
                    "TEST_SERVICE_ACTIVE": "1" if active else "0",
                    "TEST_ENABLE_FAILS": "1" if enable_fails else "0",
                    "TEST_RUNTIME_FAILS": "1" if runtime_fails else "0",
                    "TEST_SYSTEMCTL_LOG": str(log),
                },
                capture_output=True,
                text=True,
                timeout=10,
            )
            calls = log.read_text().splitlines() if log.exists() else []
            return result, calls

    def test_runtime_failure_prevents_proxy_handoff(self):
        for restart in [True, False]:
            result, calls = self.run_setup(active=True, restart=restart, runtime_fails=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(calls, ["daemon-reload"])

    def test_unpaired_host_starts_only_pairing_then_issues_token(self):
        result, calls = self.run_setup(enrolled=False, handoff=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(calls, ["daemon-reload", "enable --now tako-pairing-complete.path",
                                 "enable tako-pairing.service", "restart tako-pairing.service", "issued"])

    def test_unattended_host_requires_a_protected_handoff(self):
        result, calls = self.run_setup(enrolled=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(calls, ["daemon-reload"])
        self.assertIn("TAKO_PAIRING_TOKEN_FILE", result.stdout)

    def test_default_install_enables_stopped_service_before_starting(self):
        result, calls = self.run_setup()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertLess(calls.index("enable tako-server"), calls.index("start tako-server"))

    def test_default_install_enables_running_service_before_restarting(self):
        result, calls = self.run_setup(active=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertLess(calls.index("enable tako-server"), calls.index("restart tako-server"))

    def test_install_fails_before_starting_when_boot_startup_cannot_be_enabled(self):
        for active in [False, True]:
            with self.subTest(active=active):
                result, calls = self.run_setup(active=active, enable_fails=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("Failed to enable unit", result.stderr)
                self.assertEqual(calls, ["daemon-reload", "enable tako-server"])

    def test_refresh_repairs_boot_startup_without_restarting_running_service(self):
        result, calls = self.run_setup(active=True, restart=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(calls, [
            "daemon-reload", "is-active --quiet tako-server", "enable tako-server",
        ])
        self.assertIn("without restarting", result.stdout)

    def test_refresh_fails_when_boot_startup_cannot_be_repaired(self):
        result, _ = self.run_setup(active=True, restart=False, enable_fails=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Failed to enable unit", result.stderr)
        self.assertNotIn("OK refreshed", result.stdout)

    def test_bootstrap_does_not_enable_or_start_stopped_service(self):
        result, calls = self.run_setup(restart=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(calls, ["daemon-reload", "is-active --quiet tako-server"])
        self.assertIn("service (not started)", result.stdout)

    def test_image_bootstrap_does_not_require_systemd(self):
        result, calls = self.run_setup(restart=False, manager="none")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(calls, [])
        self.assertIn("skipped service definition install", result.stdout)


if __name__ == "__main__":
    unittest.main()
