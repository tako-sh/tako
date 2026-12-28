FROM ubuntu:26.04@sha256:a8417def3fc37c2d8cf513fe69ef871d415a45a27847779fae461c5047710edd

ADD --checksum=sha256:0144068502a1eddd2a0280ede10ef607d1ec592ce819940991203941564e8e76 --chmod=0644 \
    https://www.postgresql.org/media/keys/ACCC4CF8.asc /etc/apt/keyrings/pgdg.asc

ENV PGDATA=/var/lib/postgresql/19/docker PATH=/usr/lib/postgresql/19/bin:$PATH
# Use tini as PID 1 and remove the base image's unused Pebble supervisor.
# Reserve the volume owner before installing PGDG packages. Only Patroni runs initdb.
RUN set -eu; \
    groupadd --gid 999 postgres; \
    useradd --uid 999 --gid postgres --system --home-dir /var/lib/postgresql postgres; \
    export DEBIAN_FRONTEND=noninteractive; \
    echo 'deb [signed-by=/etc/apt/keyrings/pgdg.asc] http://apt.postgresql.org/pub/repos/apt resolute-pgdg main' > /etc/apt/sources.list.d/pgdg.list; \
    apt-get -o Acquire::Retries=3 update --error-on=any; \
    apt-get upgrade -y --no-install-recommends; \
    apt-get install -y --no-install-recommends postgresql-common=297.pgdg26.04+1; \
    echo 'create_main_cluster = false' >> /etc/postgresql-common/createcluster.conf; \
    apt-get install -y --no-install-recommends \
        postgresql-19=19.0-2.pgdg26.04+1 patroni=5.0.0-1.pgdg26.04+1 pgbackrest=2.60.2-1.pgdg26.04+1 \
        ca-certificates=20261130ubuntu0.26.04.1 python3-psycopg2=2.9.11-1build1 python3-etcd=0.4.5-7 tini=0.19.0-6; \
    rm -f /usr/bin/pebble; \
    rm -rf /var/lib/apt/lists/*; \
    install -d -o postgres -g postgres -m 0750 /var/lib/postgresql /run/postgresql \
        /etc/patroni /etc/pgbackrest /var/log/pgbackrest /var/spool/pgbackrest; \
    test ! -e /var/lib/postgresql/19/main; \
    postgres --version | grep -E '^postgres .* 19[.]'; \
    patroni --version | grep -E '^patroni 5[.]'; \
    patronictl version; pgbackrest version; \
    python3 -c 'import patroni.dcs.etcd3, psycopg2'; \
    test -f /usr/lib/postgresql/19/lib/pg_stat_statements.so; \
    for tool in pg_rewind pg_basebackup pg_isready psql pg_dump pg_restore; do "$tool" --version; done

USER postgres
STOPSIGNAL SIGTERM
EXPOSE 5432 8008
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/bin/patroni"]
CMD ["/etc/patroni/patroni.yml"]
