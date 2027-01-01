#!/bin/sh
set -eu
: "${BACKUP:?Select a backup label}" "${TARGET:?Select a timestamp with zone}"
test ! -e "$PGDATA/PG_VERSION" || { echo "Use a fresh restore volume" >&2; exit 1; }
pgbackrest --stanza=tako --set="$BACKUP" --type=time --target="$TARGET" \
    --target-timeline=latest --target-action=promote restore
# Standalone, local sockets only. Never archive back into the source cluster.
exec postgres -D "$PGDATA" -c archive_mode=off -c synchronous_standby_names= \
    -c "port=${PGPORT:-5432}" -c listen_addresses= -c 'restore_command=pgbackrest --stanza=tako archive-get %f %p'
