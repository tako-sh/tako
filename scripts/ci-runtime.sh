#!/bin/sh
# Only for the disposable Ubuntu CI runner. Use the installed production
# user units, without enrolling the test host or installing the proxy.
set -eu
TAKO_USER=${1:?missing runner account}
TAKO_HOME=${3:?missing test data directory}
roka_bins=${4:?missing Roka binary directory}
test -d "$TAKO_HOME"
SERVICE_MANAGER=systemd
test "$(id -u)" -eq 0
test "$(id -u "$TAKO_USER")" -gt 0
test -x "$2"
. scripts/server-installer/50-dependencies.sh
. scripts/server-installer/75-runtime.sh
install_pkgs() {
  sh scripts/ci-apt.sh "$@"
}
install_oci_runtime iproute2 nftables
verify_oci_subids
install -d -m 0755 /usr/local/libexec/tako
install -m 0755 "$roka_bins/roka" "$roka_bins/roka-runtime" "$roka_bins/roka-run" /usr/local/bin/
install -m 0755 "$2" /usr/local/bin/tako-runtime
install_umoci "$(uname -m)" /dev/null /usr/local/libexec/roka/umoci
install_runtime_userns_helpers
install_systemd_runtime_units
systemctl daemon-reload
backend() {
  runuser -u "$TAKO_USER" -- env XDG_RUNTIME_DIR="/run/user/$tako_uid" /usr/local/bin/roka-runtime runtime-ctl backend
}
systemctl start tako-runtime-ready.service
test "$(backend)" = roka-run
