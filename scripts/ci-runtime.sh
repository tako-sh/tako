#!/bin/sh
# Only for the disposable Ubuntu CI runner. Use the installed production
# user units, without enrolling the test host or installing the proxy.
set -eu
TAKO_USER=${1:?missing runner account}
TAKO_HOME=${3:?missing test data directory}
test -d "$TAKO_HOME"
SERVICE_MANAGER=systemd
test "$(id -u)" -eq 0
test "$(id -u "$TAKO_USER")" -gt 0
test -x "$2"
test -x "$4"
. scripts/server-installer/50-dependencies.sh
. scripts/server-installer/75-runtime.sh
apt-get update -qq
apt-get install -y --no-install-recommends iproute2 nftables
install_oci_runtime
verify_oci_subids
install -d -m 0755 /usr/local/libexec/tako
install -m 0755 "$4" /usr/local/bin/tako-run
install -m 0755 "$2" /usr/local/bin/tako-server
install_umoci "$(uname -m)" /dev/null /usr/local/libexec/tako/umoci
install_runtime_userns_helpers
install_systemd_runtime_units
systemctl daemon-reload
backend() {
  runuser -u "$TAKO_USER" -- env XDG_RUNTIME_DIR="/run/user/$tako_uid" /usr/local/bin/tako-server runtime-ctl backend
}
# Exercise the upgrade path on a live namespace owner without delegation.
if [ "${5:-}" = legacy-anchor ]; then
  unit=/etc/systemd/user/tako-runtime-anchor.service
  as_runner() {
    runuser -u "$TAKO_USER" -- env XDG_RUNTIME_DIR="/run/user/$tako_uid" \
      DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$tako_uid/bus" systemctl --user "$@"
  }
  sed -i '/^Delegate/d' "$unit"
  as_runner daemon-reload
  as_runner start tako-runtime-anchor.service
  anchor_pid=$(as_runner show -p MainPID --value tako-runtime-anchor.service)
  grep -q '/tako-runtime-anchor.service$' "/proc/$anchor_pid/cgroup"
  install_systemd_runtime_units
  systemctl daemon-reload
  : > /usr/local/libexec/tako/upgrade.prev.crun
fi
systemctl start tako-runtime-ready.service
if [ "${5:-}" = legacy-anchor ]; then
  test "$anchor_pid" = "$(as_runner show -p MainPID --value tako-runtime-anchor.service)"
  grep -q '/tako-runtime-anchor.service/driver$' "/proc/$anchor_pid/cgroup"
  test "$(backend)" = crun
  unlink /usr/local/libexec/tako/upgrade.prev.crun
fi
test "$(backend)" = tako-run
