# Sourced by run-e2e.sh. Use the installed systemd service and its actual
# management socket. Never signal every process named tako-server.
lifecycle_host() {
  local host=$1
  shift
  # Explicit `run` keeps actions such as "upgrade" out of Bun's own CLI.
  timeout 180 ssh "${SSH_OPTS[@]}" "tako@$host" timeout 170 /usr/local/bun/bin/bun run - "$@" \
    < "$WORKSPACE/e2e/docker/server/lifecycle.ts"
}

# Use a fresh TCP connection on every request. A keepalive connection to the
# old proxy cannot establish that new clients can reach the successor.
lifecycle_http() {
  local host=$1 route=$2 marker=$3 status
  status=$(curl --silent --show-error --max-time 3 --http1.1 \
    -H "Host: $route" -H 'X-Forwarded-Proto: https' -H 'Forwarded: proto=https' \
    -H 'Connection: close' -o "$TMP_ROOT/handover.body" -w '%{http_code}' \
    "http://$host:8080/") || return 1
  if [[ "$status" != 200 ]] || ! grep -Fq "$marker" "$TMP_ROOT/handover.body"; then
    echo "Unexpected response from $route: HTTP $status" >&2
    return 1
  fi
}

probe_handover() {
  local host=$1 route=$2 kind=$3 deadline=$((SECONDS + 340))
  while [[ ! -e "$TMP_ROOT/handover.done" ]]; do
    if (( SECONDS > deadline )); then echo 'Handover timed out' >&2; return 1; fi
    if [[ "$kind" == compose ]]; then
      lifecycle_http "$host" "$route" "$APP_NAME/production" || return 1
      echo "$route"
      lifecycle_http "$host" "nginx.$route" 'Baked-in Compose fixture' || return 1
      echo "nginx.$route"
    else
      lifecycle_http "$host" "$route" "Tako app" || return 1
      echo "$route"
    fi
    sleep 0.05
  done
}

upgrade_under_traffic() {
  local host=$1 route=$2 kind=$3 pid
  pid=$(lifecycle_host "$host" enter)
  [[ "$pid" =~ ^[0-9]+$ ]]
  rm -f "$TMP_ROOT/handover.done"
  : > "$TMP_ROOT/handover.log"
  probe_handover "$host" "$route" "$kind" > "$TMP_ROOT/handover.log" 2>&1 &
  HANDOVER_PROBE_PID=$!
  for _ in {1..100}; do
    if [[ $(wc -l < "$TMP_ROOT/handover.log") -ge 5 ]]; then break; fi
    sleep 0.05
  done
  [[ $(wc -l < "$TMP_ROOT/handover.log") -ge 5 ]]
  # Exercise the real upgrade installer against the same verified local
  # archive. The external GitHub release endpoint is outside this fixture.
  timeout 150 ssh "${SSH_OPTS[@]}" "e2e-admin@$host" \
    'sudo -n timeout 140 env TAKO_RESTART_SERVICE=0 TAKO_SERVER_URL=file:///opt/e2e-tako-server.tar.zst sh /opt/e2e/install-server.sh' \
    > "$TMP_ROOT/upgrade-installer.log" 2>&1
  lifecycle_host "$host" upgrade "$pid"
  sleep 1
  touch "$TMP_ROOT/handover.done"
  wait "$HANDOVER_PROBE_PID"
  unset HANDOVER_PROBE_PID
  echo "Graceful handover served $(wc -l < "$TMP_ROOT/handover.log") consecutive HTTP requests"
}

# Exercise an actual systemd failure with the packaged release and live workloads.
# Stay on the same admin SSH connection while the network agent is unavailable.
rollback_failed_upgrade() {
  local host=$1
  lifecycle_host "$host" enter
  ssh_admin "$host" 'sudo -n timeout 180 sh -eu' <<'ROLLBACK'
test -f /.dockerenv
case "$(cat /etc/hostname)" in server-ubuntu|server-alma) ;; *) exit 1;; esac
agent=tako-network-agent.service
unit=/etc/systemd/system/$agent
service=/usr/local/bin/tako-server-service
systemctl is-active --quiet "$agent"
standby=$(systemctl show -p ActiveState --value tako-server-standby.service)
before=$(sha256sum "$unit")
install -m 0755 /usr/local/bin/tako-server /usr/local/bin/tako-server.prev
TAKO_RESTART_SERVICE=0 TAKO_SERVER_URL=file:///opt/e2e-tako-server.tar.zst sh /opt/e2e/install-server.sh
# The saved unit must replace this broken one, and a failed try-restart
# must not turn a previously running agent into a permanently stopped one.
printf '\n[Service]\nRestart=no\nExecStartPre=/usr/bin/false\n' >> "$unit"
systemctl daemon-reload
if "$service" upgrade-companions; then
  echo 'Expected the agent restart to fail' >&2
  exit 1
fi
systemctl is-failed --quiet "$agent"
"$service" rollback
test "$(sha256sum "$unit")" = "$before"
systemctl is-active --quiet "$agent"
test "$(systemctl show -p ActiveState --value tako-server-standby.service)" = "$standby"
"$service" cleanup-upgrade
ROLLBACK
  lifecycle_host "$host" exit-upgrade
}

lifecycle_check_sdk() {
  local host=$1 route=$2 kind=$3
  wait_tako_management_http "$host"
  # Network-backed workflow storage can take longer than HTTP to return.
  local deadline=$((SECONDS + 60)) nonce="probe-$host-$(date +%s%N)"
  until curl --fail --silent --show-error --max-time 8 --http1.1 \
      -H "Host: $route" -H 'X-Forwarded-Proto: https' -H 'Forwarded: proto=https' \
      --data "$nonce" "http://$host:8080/lifecycle" |
    jq -e --arg nonce "$nonce" '.delivered == $nonce' >/dev/null; do
    if (( SECONDS >= deadline )); then
      echo "No successful workflow after server recovery on $host" >&2
      return 1
    fi
    sleep 0.5
  done
  if [[ "$kind" == compose ]]; then
    lifecycle_http "$host" "nginx.$route" 'Baked-in Compose fixture'
  fi
  # A fresh subscription, SDK publish, enqueue and worker-delivered event
  # verify that both ends reconnected to the successor's private sockets.
  run_channels_workflows_checks "$host" "$route"
}

run_lifecycle_checks() {
  local host=$1 route=$2 kind=$3 before after phase
  before=$(lifecycle_host "$host" snapshot "$kind")
  for phase in upgrade rollback restart crash runtime-restart runtime-crash broker-crash; do
    echo "Checking warm $kind $phase on $host"
    if [[ "$phase" == upgrade ]]; then
      upgrade_under_traffic "$host" "$route" "$kind"
    elif [[ "$phase" == rollback ]]; then
      rollback_failed_upgrade "$host"
    else
      # The proxy can be unavailable until systemd starts the successor.
      lifecycle_host "$host" "$phase"
    fi
    lifecycle_check_sdk "$host" "$route" "$kind"
    after=$(lifecycle_host "$host" snapshot "$kind")
    if [[ "$before" != "$after" ]]; then
      printf 'Container identity changed during %s\nBefore: %s\nAfter: %s\n' \
        "$phase" "$before" "$after" >&2
      return 1
    fi
  done

  # Simulate loss of all application processes while the proxy is absent.
  if [[ "$host" != server-ubuntu ]]; then return 0; fi
  echo "Checking $kind cold recovery on $host"
  ssh_admin "$host" sudo -n timeout 90 systemctl stop tako-server.service
  lifecycle_host "$host" cold "$kind"
  ssh_admin "$host" sudo -n timeout 90 systemctl start tako-server.service
  lifecycle_check_sdk "$host" "$route" "$kind"
  after=$(lifecycle_host "$host" snapshot "$kind")
  jq -e --argjson before "$before" -f "$WORKSPACE/e2e/verify-recovery.jq" <<<"$after" >/dev/null
}
