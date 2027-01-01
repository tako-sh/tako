FROM almalinux:10@sha256:ccf217024b3d5e268cc208d1edb384a1edee6359370cf6ea1ecbc42254e57375 AS installed

RUN --mount=type=secret,id=proxy_ca,mode=0444 \
  if [ -s /run/secrets/proxy_ca ]; then \
    export SSL_CERT_FILE=/run/secrets/proxy_ca CURL_CA_BUNDLE=/run/secrets/proxy_ca NODE_EXTRA_CA_CERTS=/run/secrets/proxy_ca; \
    cp /etc/dnf/dnf.conf /tmp/e2e-dnf.conf; \
    printf '\nsslcacert=/run/secrets/proxy_ca\n' >> /etc/dnf/dnf.conf; \
    trap 'cp /tmp/e2e-dnf.conf /etc/dnf/dnf.conf; rm -f /tmp/e2e-dnf.conf' EXIT; \
  fi; \
  sed -i -e 's/^mirrorlist=/#mirrorlist=/' -e 's/^# *baseurl=/baseurl=/' /etc/yum.repos.d/almalinux*.repo \
    && dnf install -y --setopt=install_weak_deps=False \
      iptables \
      openssh-server \
      openssh-clients \
      procps-ng \
      sudo polkit \
      systemd systemd-resolved dbus iproute wireguard-tools nftables \
      curl \
      unzip \
      slirp4netns netavark aardvark-dns shadow-utils bubblewrap skopeo util-linux \
      xz \
      zstd \
    && dnf clean all \
    && rm -rf /var/cache/dnf

# Keep the fixture interpreter off PATH so compiled app tests run without a host Bun command.
RUN --mount=type=bind,source=scripts/install-bun.sh,target=/tmp/install-bun.sh \
    --mount=type=secret,id=proxy_ca,mode=0444 \
  if [ -s /run/secrets/proxy_ca ]; then \
    export SSL_CERT_FILE=/run/secrets/proxy_ca CURL_CA_BUNDLE=/run/secrets/proxy_ca NODE_EXTRA_CA_CERTS=/run/secrets/proxy_ca; \
  fi; \
  BUN_INSTALL=/usr/local/bun bash /tmp/install-bun.sh bun-v1.4.4; \
  chmod -R a+rX /usr/local/bun && test -x /usr/local/bun/bin/bun && ! command -v bun

# Pre-install tako-server (with dummy binary, installer creates user/service)
COPY scripts/install-tako-server.sh /tmp/install-tako-server.sh
COPY --from=tako_bin /tako-network /tako-updater /roka /roka-runtime /roka-run /tmp/
RUN --mount=type=secret,id=proxy_ca,mode=0444 \
  if [ -s /run/secrets/proxy_ca ]; then \
    export SSL_CERT_FILE=/run/secrets/proxy_ca CURL_CA_BUNDLE=/run/secrets/proxy_ca NODE_EXTRA_CA_CERTS=/run/secrets/proxy_ca; \
    cp /etc/dnf/dnf.conf /tmp/e2e-dnf.conf; \
    printf '\nsslcacert=/run/secrets/proxy_ca\n' >> /etc/dnf/dnf.conf; \
    trap 'cp /tmp/e2e-dnf.conf /etc/dnf/dnf.conf; rm -f /tmp/e2e-dnf.conf' EXIT; \
  fi; \
  chmod +x /tmp/install-tako-server.sh \
    && ssh-keygen -A \
    && mkdir -p /run/sshd \
    && printf '#!/bin/sh\nexit 0\n' > /tmp/tako-server \
    && chmod +x /tmp/tako-server \
    && cp /tmp/tako-server /tmp/tako-agent && cp /tmp/tako-server /tmp/tako-image-worker && cp /tmp/tako-server /tmp/tako-proxy && cp /tmp/tako-server /tmp/tako-runtime && cp /tmp/tako-server /tmp/tako-provision \
    && printf '%s\n' '{"version":"0.0.0-local","breaking":false,"safe_patch":false}' > /tmp/version.json \
    && tar -cf - -C /tmp tako-agent tako-proxy tako-image-worker tako-runtime tako-network tako-provision tako-updater roka roka-runtime roka-run version.json | zstd -o /tmp/tako-server.tar.zst \
    && sha256sum /tmp/tako-server.tar.zst | awk '{print $1}' > /tmp/tako-server.tar.zst.sha256 \
    && TAKO_SERVER_URL="file:///tmp/tako-server.tar.zst" TAKO_RESTART_SERVICE=0 TAKO_SERVER_NAME=e2e sh /tmp/install-tako-server.sh \
    && rm -f /etc/ssh/ssh_host_*_key /etc/ssh/ssh_host_*_key.pub \
    && rm -f /tmp/install-tako-server.sh /tmp/tako-server /tmp/tako-server.tar.zst /tmp/tako-server.tar.zst.sha256 /tmp/tako-network /tmp/roka /tmp/roka-runtime /tmp/roka-run /tmp/tako-updater /tmp/tako-agent /tmp/tako-runtime /tmp/tako-provision /tmp/tako-proxy /tmp/tako-image-worker /tmp/version.json

COPY e2e/docker/server/entrypoint.sh /usr/local/bin/tako-e2e-entrypoint.sh
RUN --mount=type=secret,id=proxy_ca,mode=0444 \
  if [ -s /run/secrets/proxy_ca ]; then \
    export SSL_CERT_FILE=/run/secrets/proxy_ca CURL_CA_BUNDLE=/run/secrets/proxy_ca NODE_EXTRA_CA_CERTS=/run/secrets/proxy_ca; \
    cp /etc/dnf/dnf.conf /tmp/e2e-dnf.conf; \
    printf '\nsslcacert=/run/secrets/proxy_ca\n' >> /etc/dnf/dnf.conf; \
    trap 'cp /tmp/e2e-dnf.conf /etc/dnf/dnf.conf; rm -f /tmp/e2e-dnf.conf' EXIT; \
  fi; \
  chmod +x /usr/local/bin/tako-e2e-entrypoint.sh

EXPOSE 22

# The real installer checks already-installed system packages on every boot.
# Freeze metadata for this disposable image so those checks are deterministic.
RUN --mount=type=secret,id=proxy_ca,mode=0444 \
  set -eu; \
  cp /etc/dnf/dnf.conf /tmp/e2e-dnf.conf; \
  trap 'cp /tmp/e2e-dnf.conf /etc/dnf/dnf.conf; printf "\ncacheonly=True\n" >> /etc/dnf/dnf.conf; rm -f /tmp/e2e-dnf.conf' EXIT; \
  if [ -s /run/secrets/proxy_ca ]; then \
    printf '\nsslcacert=/run/secrets/proxy_ca\n' >> /etc/dnf/dnf.conf; \
  fi; \
  dnf makecache; \
  dnf clean packages

CMD ["/usr/local/bin/tako-e2e-entrypoint.sh"]
