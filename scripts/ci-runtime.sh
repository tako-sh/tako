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
systemctl start tako-runtime-ready.service
test "$(backend)" = tako-run
