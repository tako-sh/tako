#!/bin/sh
# Run from a private bundle on the matching host.
set -eu
cd "$(dirname "$0")"
pg() { docker compose exec -T postgres "$@"; }
backup() { pg pgbackrest --stanza=tako "$@"; }
writer() {
  pg psql -XAtqw -v ON_ERROR_STOP=1 -c "SELECT NOT pg_is_in_recovery() AND NOT current_setting('transaction_read_only')::boolean"
}
case "${1:-}" in
  init)
    # Only the container user can read its own TLS and S3 files.
    chown -R 999:999 postgres etcd router
    test -z "$(docker compose ps -aq etcd)"
    ETCD_STATE=new docker compose up -d etcd
    ;;
  seed)
    grep -qx 'NODE=1' .env
    test -z "$(docker compose ps -aq postgres)"
    PATRONI_CONFIG=bootstrap.yml docker compose up --wait --wait-timeout 150 postgres
    backup stanza-create
    # Subsequent starts must never seed a second cluster after DCS loss.
    docker compose up --wait --wait-timeout 150 postgres router
    ;;
  start)
    docker compose up --wait --wait-timeout 150 postgres router
    ;;
  full|incr)
    role=$(writer)
    case "$role" in
      f) exit 0 ;;
      t) backup --type="$1" backup ;;
      *) echo 'Unable to determine PostgreSQL role' >&2; exit 1 ;;
    esac
    ;;
  check)
    docker compose ps
    pg patronictl -c /etc/patroni/patroni.yml list
    role=$(writer)
    if [ "$role" = t ]; then backup check; fi
    ;;
  *) echo 'Expected a test operation' >&2; exit 2 ;;
esac
