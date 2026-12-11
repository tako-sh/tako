FROM docker:29.10.1-dind@sha256:788c403e819858c41171119a6fa32ac79431d3ea5b50596a9712a5a7db5a1679 AS docker

FROM ubuntu:26.04@sha256:d66b366dac61b575bee2aef07e9c26e8070096fbe84a3d4d3eb0da069b5d76db AS clean

ENV DEBIAN_FRONTEND=noninteractive

# An Ubuntu mirror close to the builder, such as GitHub runners' Azure one;
# without it, packages come from archive.ubuntu.com.
ARG APT_MIRROR=

RUN --mount=type=secret,id=proxy_ca,mode=0444 \
  if [ -n "$APT_MIRROR" ]; then \
    sed -i -e "s|http://archive.ubuntu.com/ubuntu|$APT_MIRROR|g" \
      -e "s|http://security.ubuntu.com/ubuntu|$APT_MIRROR|g" \
      /etc/apt/sources.list.d/ubuntu.sources; \
  fi; \
  if [ -s /run/secrets/proxy_ca ]; then \
    export SSL_CERT_FILE=/run/secrets/proxy_ca CURL_CA_BUNDLE=/run/secrets/proxy_ca NODE_EXTRA_CA_CERTS=/run/secrets/proxy_ca; \
    printf 'Acquire::https::CaInfo "/run/secrets/proxy_ca";\n' > /tmp/e2e-apt.conf; \
    export APT_CONFIG=/tmp/e2e-apt.conf; \
    trap 'rm -f /tmp/e2e-apt.conf' EXIT; \
    sed -i 's|http://|https://|g' /etc/apt/sources.list.d/*.sources; \
  fi; \
  set -eu; \
  for attempt in 1 2 3 4 5; do \
    rm -rf /var/lib/apt/lists/*; \
    if apt-get -o Acquire::Retries=5 -o APT::Update::Error-Mode=any update \
      && apt-get install -y --no-install-recommends \
        openssh-server \
        bash \
        ca-certificates \
        curl \
        git \
        iptables \
        netcat-openbsd \
        sudo \
        systemd systemd-sysv systemd-resolved libpam-systemd dbus iproute2 wireguard-tools nftables podman python3 \
        xz-utils \
        zstd; then \
      rm -rf /var/lib/apt/lists/*; rm -f /etc/ssh/ssh_host_*_key /etc/ssh/ssh_host_*_key.pub; \
      exit 0; \
    fi; \
    if [ "$attempt" = "5" ]; then \
      exit 1; \
    fi; \
    sleep $((attempt * 10)); \
  done


# The disposable host runs its own engine; never mount the executor's socket.
# Docker 29 dind ships no containerd binary; dockerd starts its embedded one.
COPY --from=docker /usr/local/bin/docker /usr/bin/docker
COPY --from=docker /usr/local/bin/docker-proxy /usr/local/bin/docker-init /usr/local/bin/dockerd /usr/local/bin/containerd-shim-runc-v2 /usr/local/bin/runc /usr/local/bin/
COPY --from=docker /usr/local/libexec/docker/cli-plugins/ /usr/local/libexec/docker/cli-plugins/

# Start Ubuntu with no Tako binaries, units, or enrollment state.
COPY e2e/docker/server/entrypoint.sh /usr/local/bin/tako-e2e-entrypoint.sh
RUN --mount=type=secret,id=proxy_ca,mode=0444 \
  if [ -s /run/secrets/proxy_ca ]; then \
    export SSL_CERT_FILE=/run/secrets/proxy_ca CURL_CA_BUNDLE=/run/secrets/proxy_ca NODE_EXTRA_CA_CERTS=/run/secrets/proxy_ca; \
    printf 'Acquire::https::CaInfo "/run/secrets/proxy_ca";\n' > /tmp/e2e-apt.conf; \
    export APT_CONFIG=/tmp/e2e-apt.conf; \
    trap 'rm -f /tmp/e2e-apt.conf' EXIT; \
  fi; \
  chmod +x /usr/local/bin/tako-e2e-entrypoint.sh

EXPOSE 22

CMD ["/usr/local/bin/tako-e2e-entrypoint.sh"]

# The standalone sudo and kernel-helper checks need the installed user and units
# before building Rust. Only those jobs select this stage.
FROM clean AS installed
RUN --mount=type=bind,source=scripts,target=/source/scripts \
    --mount=type=tmpfs,target=/tmp \
    --mount=type=secret,id=proxy_ca,mode=0444 \
  set -eu; \
  if [ -s /run/secrets/proxy_ca ]; then \
    export SSL_CERT_FILE=/run/secrets/proxy_ca CURL_CA_BUNDLE=/run/secrets/proxy_ca; \
    printf 'Acquire::https::CaInfo "/run/secrets/proxy_ca";\n' > /tmp/e2e-apt.conf; \
    export APT_CONFIG=/tmp/e2e-apt.conf; \
  fi; \
  printf '#!/bin/sh\nexit 0\n' > /tmp/tako-server; \
  chmod +x /tmp/tako-server; \
  tar -cf /tmp/release.tar -C /tmp tako-server -C /source scripts/tako-network-helper.py; \
  zstd -q /tmp/release.tar -o /tmp/tako-server.tar.zst; \
  sha256sum /tmp/tako-server.tar.zst | cut -d' ' -f1 > /tmp/tako-server.tar.zst.sha256; \
  TAKO_SERVER_URL=file:///tmp/tako-server.tar.zst TAKO_RESTART_SERVICE=0 TAKO_SERVER_NAME=e2e \
    sh /source/scripts/install-tako-server.sh

# Compose exercises first install on the unmodified host.
FROM clean
