#!/bin/sh
# From a disposable, delegated user scope. The controller alone owns this
# scope. Keep the driver and the transient task leaves as siblings.
set -eu
if [ "$(id -u)" = 0 ]; then
    echo "Run as an unprivileged user in a disposable user scope" >&2
    exit 1
fi
scope=$(sed -n 's|^0::/||p' /proc/self/cgroup)
case "$scope" in
    */tako-launch-test-*.scope) ;;
    *) echo "Expected a dedicated tako-launch-test user scope" >&2; exit 1 ;;
esac
parent=/sys/fs/cgroup/$scope
mkdir "$parent/driver"
echo $$ > "$parent/driver/cgroup.procs"
echo '+cpu +memory +pids' > "$parent/cgroup.subtree_control"
exec unshare --map-root-user --map-auto --mount --net --propagation private -- "$@"
