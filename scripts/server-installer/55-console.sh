
# Console registration is independent of native pairing. The key is used
# exclusively by the unprivileged, outbound-only metrics reporter.
connect_console() (
  set -eu
  # An existing host may have been installed from a local archive with wget.
  # Install only the missing reporter tools, keeping the native services intact.
  set --
  for tool in curl openssl; do
    if ! need_cmd "$tool"; then set -- "$@" "$tool"; fi
  done
  if [ "$#" -gt 0 ]; then install_pkgs "$@" </dev/null; fi
  umask 077
  directory=/etc/tako-console
  if [ -L "$directory" ]; then echo 'error: unsafe Console directory' >&2; exit 1; fi
  install -d -o root -g root -m 0700 "$directory"
  staging="$(mktemp -d "$directory/.install.XXXXXX")"
  trap 'rm -rf "$staging"' EXIT
  trap 'exit 1' HUP INT TERM
  openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:prime256v1 -out "$staging/key"
  openssl pkey -in "$staging/key" -pubout -outform DER -out "$staging/public"
  public="$(openssl base64 -A -in "$staging/public")"
  printf 'tako-enroll-0\n%s' "$console_token" |
    openssl dgst -sha256 -sign "$staging/key" -out "$staging/proof"
  proof="$(openssl base64 -A -in "$staging/proof")"

  # Pass headers via stdin. Never follow a redirect with the credential.
  status="$(printf 'Authorization: Bearer %s\nX-Tako-Key: %s\nX-Tako-Signature: %s\n' "$console_token" "$public" "$proof" |
    curl -q -sS --connect-timeout 8 --max-time 25 --header @- -X POST \
      --output /dev/null --write-out '%{http_code}' "$console_url/api/servers/enroll")" || {
    echo 'error: could not reach Console. Check Servers before generating a new command.' >&2
    exit 1
  }
  unset console_token
  if [ "$status" != 204 ]; then
    echo "error: Console enrollment failed (HTTP $status). Check the server and regenerate the command in Console." >&2
    exit 1
  fi
  # Replace the origin and key together. The first line is a validated
  # HTTPS origin (or a local test origin), followed by an unencrypted PEM.
  { printf '%s\n' "$console_url"; cat "$staging/key"; } > "$staging/identity"
  mv -f "$staging/identity" "$directory/identity"

  cat > "$staging/report" <<'REPORT'
#!/bin/sh
# No remote commands, SSH access, network membership or access to app secrets.
set -eu
# systemd opens the root-only identity before dropping privileges. The key
# lives in a private /run directory for the lifetime of this oneshot only.
umask 077
IFS= read -r origin
key="$RUNTIME_DIRECTORY/key"
cat > "$key"
cpu() {
  awk '/^cpu / { total=0; for(i=2;i<=9;i++) total+=$i; idle=$5+$6 }
       /^cpu[0-9]+ / { cores++ }
       END {printf "%.0f %.0f %d\n", total, idle, cores}' /proc/stat
}
before="$(cpu)"
sleep 1
after="$(cpu)"
sample="$(awk -v first="$before" -v last="$after" '
  /^MemTotal:/ {mem=$2}
  /^MemAvailable:/ {avail=$2}
  END {
    split(first,a); split(last,b); delta=b[1]-a[1]
    if (delta<=0 || !mem || avail=="" || !b[3]) exit 1
    busy=100*(1-(b[2]-a[2])/delta)
    printf "{\"cpuPercent\":%.2f,\"cpuCores\":%d,\"memoryUsedBytes\":%.0f,\"memoryTotalBytes\":%.0f", \
      (busy<0 ? 0 : busy>100 ? 100 : busy), b[3], (mem-avail)*1024, mem*1024
  }' /proc/meminfo)"
disk="$(df -Pk / | awk 'NR==2 && $2>0 {printf ",\"diskUsedBytes\":%.0f,\"diskTotalBytes\":%.0f", $3*1024, $2*1024}')"
body="$sample$disk}"
timestamp="$(date +%s)"
public="$(openssl pkey -in "$key" -pubout -outform DER | openssl base64 -A)"
proof="$(printf 'tako-metrics-0\n%s\n%s' "$timestamp" "$body" |
  openssl dgst -sha256 -sign "$key" | openssl base64 -A)"
[ -n "$public" ] && [ -n "$proof" ] || exit 1
status="$(curl -q -sS --connect-timeout 8 --max-time 20 --output /dev/null --write-out '%{http_code}' \
  --header 'Content-Type: application/json' --header "X-Tako-Key: $public" \
  --header "X-Tako-Time: $timestamp" --header "X-Tako-Signature: $proof" \
  --data-binary "$body" "$origin/api/metrics")"
case "$status" in
  204|429) ;;
  *) echo "Console report rejected (HTTP $status)" >&2; exit 1 ;;
esac
REPORT
  install -m 0755 "$staging/report" /usr/local/libexec/tako/console-report
  cat > /etc/systemd/system/tako-console-report.service <<'UNIT'
[Unit]
Description=Send signed server metrics to Tako Console
After=network-online.target

[Service]
Type=oneshot
DynamicUser=yes
RuntimeDirectory=tako-console-report
RuntimeDirectoryMode=0700
StandardInput=file:/etc/tako-console/identity
ExecStart=/usr/local/libexec/tako/console-report
Environment=LC_ALL=C
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
PrivateDevices=true
NoNewPrivileges=true
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6
CapabilityBoundingSet=
UNIT
  cat > /etc/systemd/system/tako-console-report.timer <<'UNIT'
[Unit]
Description=Report metrics to Tako Console every minute

[Timer]
OnActiveSec=1s
OnUnitActiveSec=60s
AccuracySec=1s

[Install]
WantedBy=timers.target
UNIT
  chmod 0644 /etc/systemd/system/tako-console-report.service /etc/systemd/system/tako-console-report.timer
  systemctl daemon-reload
  systemctl enable tako-console-report.timer
  systemctl restart tako-console-report.timer
  echo 'OK registered this server with Tako Console. Signed metrics will appear shortly.'
)

if [ -n "${console_requested:-}" ]; then
  if ! is_enabled "$TAKO_RESTART_SERVICE" || [ "$SERVICE_MANAGER" != systemd ]; then
    echo 'error: Console enrollment requires a live systemd host' >&2
    exit 1
  fi
  # Reissuing a command must not upgrade or restart a running server.
  if [ -f /usr/local/libexec/tako/installed-pairing.sha256 ] &&
     sha256sum --check --status /usr/local/libexec/tako/installed-pairing.sha256; then
    connect_console
    exit 0
  fi
fi
