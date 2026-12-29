#!/bin/sh
# Exercise private service discovery and the production preparation boundary.
set -eu
test "$(id -u)" = 0
test "$#" = 0
# A real application request has to traverse Aardvark, the namespace relay
# and a current service placement. The normal web healthcheck uses localhost.
runtime="/run/user/$(id -u tako)"
runuser -u tako -- env XDG_RUNTIME_DIR="$runtime" DBUS_SESSION_BUS_ADDRESS="unix:path=$runtime/bus" sh -eu <<'CHECK_RELAY'
web=$(/usr/local/bin/tako-runtime runtime-ctl list | /usr/local/bun/bin/bun -e '
const items = await new Response(Bun.stdin).json();
const web = items.find((item) => item.running && item.labels?.["sh.tako.compose.service"] === "web");
if (!web) process.exit(1);
console.log(web.id);
')
test -n "$web"
/usr/local/bin/tako-runtime runtime-ctl exec "$web" bun -e '
  for (const host of ["web.internal", "bun-redis.internal"]) {
    let ready = false;
    for (let attempt = 0; attempt < 20; attempt++) {
      try {
        const response = await fetch(`http://${host}/health`, {signal: AbortSignal.timeout(1500)});
        if (response.ok && await response.text() === "ok") {
          ready = true;
          break;
        }
      } catch {}
      await Bun.sleep(500);
    }
    if (!ready) throw new Error(`private Compose service ${host} did not respond`);
  }
'
CHECK_RELAY
app=bun-redis/production
root="/opt/tako/apps/$app"
release=$(readlink -f "$root/current")
identity=$(stat -c %G "$root")
test "$(id -u "$identity")" != "$(id -u tako)"
private="$root/compose"
test "$(stat -c %U:%a "$private")" = tako:700
record=$(find "$private" -type f -name oci.json -print -quit)
if [ -z "$record" ]; then
  echo "No private OCI preparation found under $private" >&2
  exit 1
fi
test "$(stat -c %U:%a "$record")" = tako:600
source=$(/usr/local/bun/bin/bun -e '
import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
const manifest = process.argv[1];
const parsed = JSON.parse(readFileSync(manifest, "utf8"));
console.log(resolve(dirname(manifest), parsed.app_dir ?? ""));
' "$release/app.json"
)
setpriv --reuid="$identity" --regid="$identity" --groups=tako-app --no-new-privs sh -s -- "$source" "$private" "$record" <<'SH'
set -eu
if ls "$2" >/dev/null 2>&1; then exit 1; fi
if cat "$3" >/dev/null 2>&1; then exit 2; fi
if (printf '{}' > "$3") 2>/dev/null; then exit 3; fi
# The app cannot change release metadata or add new build inputs.
if (printf bad > "$1/compose.yaml") 2>/dev/null; then exit 4; fi
if (printf bad > "$1/Dockerfile") 2>/dev/null; then exit 5; fi
SH
# Simulate corruption of the service-owned working copy. Restart and rollback
# must use the private prepared model and retained images.
runuser -u tako -- sh -eu -s -- "$source" <<'SH'
test -s "$1/compose.yaml"
printf '%s\n' 'services: {web: {image: busybox, privileged: true, pid: host}}' > "$1/compose.yaml"
printf '%s\n' '{"web":"untrusted-image"}' > "$1/.tako-compose-images.json"
printf '%s\n' 'FROM invalid-build-input' > "$1/Dockerfile"
SH
