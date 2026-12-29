#!/usr/bin/env bash
# Run from a workstation against a dedicated fixture VM. This observer
# cannot reboot the machine. The operator initiates a real VM reboot.
set -euo pipefail

if [[ $# != 3 || ( $1 != standalone && $1 != compose ) || $2 == -* ]]; then
  echo "Usage: $0 standalone|compose ssh-admin@disposable-host https://fixture.domain" >&2
  exit 2
fi
kind=$1
host=$2
url=${3%/}
root=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
remote() {
  timeout 25 ssh -o ConnectTimeout=5 -o BatchMode=yes "$host" "$@"
}

snapshot() {
  remote 'uid=$(id -u tako) && sudo -n -H -u tako env XDG_RUNTIME_DIR=/run/user/$uid DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$uid/bus bun - snapshot' "$kind" \
    < "$root/docker/server/lifecycle.ts"
}

check_worker() {
  local nonce="reboot-$RANDOM-$(date +%s)"
  curl --fail --show-error --silent --max-time 10 --data "$nonce" "$url/lifecycle" |
    jq -e --arg nonce "$nonce" '.delivered == $nonce' >/dev/null
}

read_marker() {
  curl --fail --show-error --silent --max-time 10 "$url/data" |
    jq -ceS --arg marker "$marker" 'select(.value == $marker and (.uid|type) == "number" and (.gid|type) == "number")'
}

boot=$(remote cat /proc/sys/kernel/random/boot_id)
[[ "$boot" =~ ^[0-9a-f-]{36}$ ]]
check_worker
if [[ "$kind" == compose ]]; then
  marker="reboot-$boot"
  curl --fail --show-error --silent --max-time 10 -H 'Content-Type: application/json' \
    --data "{\"value\":\"$marker\"}" "$url/data" >/dev/null
  data=$(read_marker)
fi
before=$(snapshot)
echo "Baseline verified for $boot. Reboot the disposable VM now. Waiting up to five minutes."
deadline=$((SECONDS + 300))
while (( SECONDS < deadline )); do
  sleep 3
  current=$(remote cat /proc/sys/kernel/random/boot_id 2>/dev/null) || continue
  if [[ ! "$current" =~ ^[0-9a-f-]{36}$ || "$current" == "$boot" ]]; then continue; fi
  remote 'systemctl is-active --quiet tako-agent.service && systemctl is-active --quiet tako-proxy.service' || continue
  check_worker || continue
  after=$(snapshot) || continue
  jq -e --argjson before "$before" -f "$root/verify-recovery.jq" <<<"$after" >/dev/null
  if [[ "$kind" == compose ]]; then
    [[ $(read_marker) == "$data" ]] || { echo "SDK data or ownership changed" >&2; exit 1; }
  fi
  echo "Verified new host boot $current, restored $kind processes and completed a fresh workflow."
  exit 0
done
echo "No verified host reboot and workload recovery within the deadline" >&2
exit 1
