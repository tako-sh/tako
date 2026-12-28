FROM postgres:19.0-trixie@sha256:a3b48114862b375a73475637947e96ac529f8833eb805f85e9b3c7257e5f03e8

# The official image supplies the Debian and PGDG signing keys and sources.
# Patroni already runs as postgres, so the root entrypoint helper is unnecessary.
RUN set -eu; \
    apt-get -o Acquire::Retries=3 update --error-on=any; \
    export DEBIAN_FRONTEND=noninteractive; \
    apt-get install -y --no-install-recommends \
        patroni=5.0.0-1.pgdg13+1 pgbackrest=2.60.2-1.pgdg13+1 \
        python3-psycopg2=2.9.10-1.pgdg130+2 python3-etcd=0.4.5-6 \
        ca-certificates=20250419+deb13u1 tini=0.19.0-3+b8; \
    rm /usr/local/bin/gosu; \
    rm -rf /var/lib/apt/lists/*; \
    install -d -o postgres -g postgres -m 0750 \
        /etc/patroni /etc/pgbackrest /var/log/pgbackrest /var/spool/pgbackrest; \
    test "$PGDATA" = /var/lib/postgresql/19/docker; \
    postgres --version | grep -E '^postgres .* 19[.]'; \
    patroni --version | grep -E '^patroni 5[.]'; \
    patronictl version; pgbackrest version; \
    python3 -c 'import patroni.dcs.etcd3, psycopg2'; \
    test -f "$(pg_config --pkglibdir)/pg_stat_statements.so"; \
    for tool in pg_rewind pg_basebackup pg_isready psql pg_dump pg_restore; do "$tool" --version; done

USER postgres
STOPSIGNAL SIGTERM
EXPOSE 8008
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/bin/patroni"]
CMD ["/etc/patroni/patroni.yml"]
