# syntax=docker/dockerfile:1.29@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183

FROM ubuntu:26.04@sha256:d66b366dac61b575bee2aef07e9c26e8070096fbe84a3d4d3eb0da069b5d76db

# Lightweight SSH-accessible debug server image for installer/deploy testing.
RUN apt-get update && apt-get install -y --no-install-recommends \
    openssh-server systemd dbus libpam-systemd zstd \
    bash \
    curl \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# Build a clean SSH target. testbed:install stages the actual release bundle.
RUN rm -f /etc/ssh/ssh_host_* && \
    mkdir -p /var/run/sshd /run/sshd /root/.ssh && \
    chmod 700 /root/.ssh && \
    sed -i 's/^#\?PermitRootLogin .*/PermitRootLogin prohibit-password/' /etc/ssh/sshd_config && \
    sed -i 's/^#\?PubkeyAuthentication .*/PubkeyAuthentication yes/' /etc/ssh/sshd_config && \
    sed -i 's/^#\?PasswordAuthentication .*/PasswordAuthentication no/' /etc/ssh/sshd_config && \
    sed -i 's|^#\?AuthorizedKeysFile .*|AuthorizedKeysFile .ssh/authorized_keys|' /etc/ssh/sshd_config

COPY docker/install-authorized-key.sh /usr/local/bin/install-authorized-key
RUN chmod +x /usr/local/bin/install-authorized-key

EXPOSE 22
ENTRYPOINT ["/usr/local/bin/install-authorized-key"]
CMD ["/usr/sbin/sshd", "-D", "-e"]
