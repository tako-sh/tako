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
        unzip \
        iptables \
        sudo polkitd \
        systemd systemd-sysv systemd-resolved libpam-systemd dbus iproute2 wireguard-tools nftables dbus-user-session \
        slirp4netns uidmap netavark aardvark-dns bubblewrap skopeo util-linux \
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


# Keep the fixture interpreter off PATH so compiled app tests run without a host Bun command.
RUN --mount=type=bind,source=scripts/install-bun.sh,target=/tmp/install-bun.sh \
    --mount=type=secret,id=proxy_ca,mode=0444 \
  if [ -s /run/secrets/proxy_ca ]; then \
    export SSL_CERT_FILE=/run/secrets/proxy_ca CURL_CA_BUNDLE=/run/secrets/proxy_ca NODE_EXTRA_CA_CERTS=/run/secrets/proxy_ca; \
  fi; \
  BUN_INSTALL=/usr/local/bun bash /tmp/install-bun.sh bun-v1.4.4; \
  chmod -R a+rX /usr/local/bun && test -x /usr/local/bun/bin/bun && ! command -v bun

# Start Ubuntu with no Tako binaries, units, or enrollment state.
COPY e2e/docker/server/entrypoint.sh /usr/local/bin/tako-e2e-entrypoint.sh
RUN --mount=type=bind,source=scripts,target=/source/scripts \
    --mount=type=tmpfs,target=/tmp \
    --mount=type=secret,id=proxy_ca,mode=0444 \
  if [ -s /run/secrets/proxy_ca ]; then \
    export SSL_CERT_FILE=/run/secrets/proxy_ca CURL_CA_BUNDLE=/run/secrets/proxy_ca NODE_EXTRA_CA_CERTS=/run/secrets/proxy_ca; \
    printf 'Acquire::https::CaInfo "/run/secrets/proxy_ca";\n' > /tmp/e2e-apt.conf; \
    export APT_CONFIG=/tmp/e2e-apt.conf; \
    trap 'rm -f /tmp/e2e-apt.conf' EXIT; \
  fi; \
  set -eu; . /source/scripts/server-installer/50-dependencies.sh; \
  . /source/scripts/server-installer/51-broker.sh; \
  install_umoci "$(uname -m)" /tmp/umoci /usr/local/libexec/roka/umoci; \
  install_broker_tools "$(uname -m)" /tmp /usr/local/libexec/tako; \
  chmod +x /usr/local/bin/tako-e2e-entrypoint.sh

EXPOSE 22

CMD ["/usr/local/bin/tako-e2e-entrypoint.sh"]

# The standalone sudo and kernel-helper checks need the installed user and units
# before building the proxy. Only those jobs select this stage.
FROM clean AS installed
RUN --mount=type=bind,from=tako_bin,target=/binaries \
    --mount=type=bind,source=scripts,target=/source/scripts \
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
  cp /tmp/tako-server /tmp/tako-agent; cp /tmp/tako-server /tmp/tako-image-worker; cp /tmp/tako-server /tmp/tako-proxy; cp /tmp/tako-server /tmp/tako-runtime; cp /tmp/tako-server /tmp/tako-provision; \
  printf '%s\n' '{"version":"0.0.0-local","breaking":false,"safe_patch":false}' > /tmp/version.json; \
  tar -cf /tmp/release.tar -C /tmp tako-agent tako-proxy tako-image-worker tako-runtime tako-provision version.json -C /binaries tako-network tako-updater roka roka-runtime roka-run; \
  zstd -q /tmp/release.tar -o /tmp/tako-server.tar.zst; \
  sha256sum /tmp/tako-server.tar.zst | cut -d' ' -f1 > /tmp/tako-server.tar.zst.sha256; \
  TAKO_SERVER_URL=file:///tmp/tako-server.tar.zst TAKO_RESTART_SERVICE=0 TAKO_SERVER_NAME=e2e \
    sh /source/scripts/install-tako-server.sh

# Compose exercises first install on the unmodified host.
FROM clean
