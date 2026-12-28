#!/bin/sh
# Disposable Compose lab only. Run once as postgres inside the setup container.
set -eu
umask 077
cd /etc/patroni
mkdir issued  # Refuse to replace an existing lab's identities.
cd issued
openssl req -x509 -newkey rsa:2048 -nodes -days 7 -subj /CN=tako-lab \
    -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign,cRLSign" \
    -keyout /tmp/ca.key -out /tmp/ca.crt 2>/dev/null
secret() { openssl rand -hex 24; }
admin=$(secret)
superuser=$(secret)
replication=$(secret)
s3=$(secret)
cipher=$(secret)
cluster=$(openssl rand -hex 12)
for node in pg1 pg2 pg3 etcd1 etcd2 etcd3 store; do
    mkdir "$node"
    cp /tmp/ca.crt "$node/"
    openssl req -new -newkey rsa:2048 -nodes -subj "/CN=$node" \
        -keyout "$node/node.key" -out /tmp/leaf.csr 2>/dev/null
    printf 'subjectAltName=DNS:%s,DNS:localhost,IP:127.0.0.1\n' "$node" >/tmp/ext
    openssl x509 -req -in /tmp/leaf.csr -CA /tmp/ca.crt -CAkey /tmp/ca.key \
        -days 7 -extfile /tmp/ext -out "$node/node.crt" 2>/dev/null
    case $node in
        pg*)
            sed -e "s/@NODE@/$node/g" -e "s/@ADMIN@/$admin/g" \
                -e "s/@SUPERUSER@/$superuser/g" -e "s/@REPLICATION@/$replication/g" \
                /example/patroni.yml >"$node/patroni.yml"
            if [ "$node" = pg1 ]; then
                cat "$node/patroni.yml" /example/bootstrap.yml >"$node/bootstrap.yml"
            fi
            sed -e "s/@S3@/$s3/g" -e "s/@CIPHER@/$cipher/g" -e "s/@CLUSTER@/$cluster/g" \
                /example/pgbackrest.conf >"$node/pgbackrest.conf"
            printf '*:5432:postgres:postgres:%s\n' "$superuser" >"$node/client.pgpass" ;;
        store) printf 'tako,%s\n' "$s3" >store/auth ;;
    esac
done
