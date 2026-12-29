#!/bin/sh
set -eu

test -s /run/authorized_keys
ssh-keygen -A
install -d -m 700 /root/.ssh
install -m 600 /run/authorized_keys /root/.ssh/authorized_keys
chown root:root /root/.ssh/authorized_keys
exec "$@"
