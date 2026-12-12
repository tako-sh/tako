# Offline cutover from the Podman image release

Use this procedure only on a host enrolled with the image-only Podman release,
using the `tako` account, default storage and `/opt/tako`. A clean installation
needs no migration tool or Podman. The new installer stops before changing
an existing Podman installation if it finds the old namespace service.

## Before scheduling downtime

1. Inventory all active **and retained** releases. A registry image must use
   an immutable `repository@sha256:…` reference. For a mutable tag, identify the
   exact image used by the old release and deploy its verified digest or a
   client-built bundle. Retire a mutable historical release only after
   establishing and testing an equivalent rollback release. The tool refuses
   mutable tags, missing named volumes, unfinished uploads, unsupported
   drivers and incompatible ID mappings. Never edit an archive to bypass
   validation.
2. Verify registry availability and credentials from the target network.
   Locally built releases retain their image data under `archives/`. Digest
   references may still require a registry pull during first activation or
   rollback. If a registry is unavailable, prepare bundled releases before
   cutover. The migration itself requires no registry access.
3. Record the current enabled units, service UID/GID, subordinate ranges,
   server version, application health checks and expected volume contents.
   Keep a tested, consistent recovery snapshot including the OS, service
   account home, Podman store, application data, database state, archives,
   network settings, binaries and units. Allow space for a second copy of
   every volume and the prepared images. Plan to keep writes paused through
   acceptance.

## Copy while quiescent

Use a trusted checkout on the server. Run as an administrator. Block deployments
and external traffic and finish pending jobs first. Stop other containers run
by the `tako` account separately. The following commands stop only the
managed workloads. Keep the original Podman installation and data.

```sh
set -eu
uid=$(id -u tako)
sudo systemctl disable --now tako-server.service tako-server-standby.service
sudo systemctl start "user@$uid.service"
as_tako() {
  sudo -u tako -H env XDG_RUNTIME_DIR="/run/user/$uid" \
    DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$uid/bus" "$@"
}
as_tako podman stop --filter label=sh.tako.managed=true --time 60
sudo systemctl stop tako-podman-runtime.service
sudo install -m 0755 scripts/migrate-podman-volumes.py /usr/local/sbin/tako-migrate
as_tako /usr/local/sbin/tako-migrate
```

On Ubuntu hosts with restricted user namespaces, use the installer's
service-specific profile for the mapping check. Run this from the same
trusted checkout before retrying the dry run.

```sh
sudo sh -ec '. scripts/server-installer/50-dependencies.sh; TAKO_USER=tako; install_runtime_userns_helpers'
```

Investigate any dry-run failure with the old installation still available.
Once the dry run succeeds and the backup is complete, publish the copies.

```sh
as_tako /usr/local/sbin/tako-migrate --apply
```

The script runs filesystem operations inside the old rootless mapping. It
checks that the new mapping is identical and compares file hashes, ownership,
permissions, modification times, hard links, symlinks and extended attributes.
It publishes the complete verified volume tree under
`~tako/.local/share/tako-runtime/volumes` by atomic rename. An existing
destination must match exactly. Original Podman volumes, release history
and registry aliases are never overwritten. Persistent Unix sockets and
other special files need application-specific handling before migration.

## Start and verify

Only after a successful apply, retire the old unit and run the new installer.
Keep the directory with the retired unit outside the systemd search path.

```sh
sudo install -d -m 0700 /var/lib/tako-retired
sudo test ! -e /var/lib/tako-retired/tako-podman-runtime.service
sudo mv /etc/systemd/system/tako-podman-runtime.service /var/lib/tako-retired/
for old in "/etc/systemd/system/user@$uid.service.d/60-tako-podman.conf" /usr/local/libexec/tako/check-podman; do
  if sudo test -f "$old"; then sudo mv "$old" /var/lib/tako-retired/; fi
done
if sudo test -f /usr/local/libexec/tako/podman-linger-owner; then
  sudo test ! -e /usr/local/libexec/tako/runtime-linger-owner
  sudo mv /usr/local/libexec/tako/podman-linger-owner /usr/local/libexec/tako/runtime-linger-owner
fi
sudo systemctl daemon-reload
sudo sh scripts/install-tako-server.sh
as_tako /usr/local/bin/tako-server runtime-ctl check
as_tako systemctl --user is-active tako-runtime-anchor tako-runtime-network tako-runtime
sudo systemctl is-active tako-server
```

Verify every application, worker, shared-data path and expected volume record.
Check one historical rollback and the return to the active release before
admitting writes. If checks fail, keep traffic blocked, stop the new proxy,
drain tasks with `as_tako /usr/local/bin/tako-server runtime-ctl reset`, stop all three user
services, and restore the quiescent snapshot and original enabled units.
Never run both runtimes against the same writable application data. After
writes resume, rolling back requires a data reconciliation plan for every
stateful service. Do not reuse the old Podman copies as current data.
