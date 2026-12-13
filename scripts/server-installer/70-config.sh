
run_tako_server() {
  runuser -u "$TAKO_USER" -- /usr/local/bin/tako-server --data-dir "$TAKO_HOME" "$@"
}

configure_server_name() {
  if [ -z "${TAKO_SERVER_NAME:-}" ]; then
    existing="$(run_tako_server --server-name)"
    if [ -n "$existing" ]; then
      echo "OK server name already configured: $existing"
      return
    fi
    if ! is_enabled "$TAKO_RESTART_SERVICE"; then
      return
    fi
    TAKO_SERVER_NAME="$(hostname -s 2>/dev/null || hostname 2>/dev/null || true)"
  fi

  if [ -n "$TAKO_SERVER_NAME" ]; then
    run_tako_server --server-name="$TAKO_SERVER_NAME" >/dev/null
    echo "OK server name set to '$TAKO_SERVER_NAME'"
  fi
}

configure_server_name
configure_public_ports
