#!/bin/sh
# Hosted runners include third-party feeds unrelated to the Ubuntu packages
# used here. A failure in one of those feeds must not block the test suites.
set -eu
sources=/etc/apt/sources.list.d/ubuntu.sources
if [ ! -s "$sources" ]; then
  sources=/etc/apt/sources.list
fi
ubuntu_apt() {
  apt-get -o Acquire::Retries=5 -o "Dir::Etc::sourcelist=$sources" \
    -o Dir::Etc::sourceparts=- "$@"
}
ubuntu_apt update -qq
ubuntu_apt install -y --no-install-recommends "$@"
