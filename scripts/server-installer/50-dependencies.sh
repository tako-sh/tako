
# Some shells report any existing absolute path as a command.
need_cmd() {
  case "$1" in
    /*) [ -f "$1" ] && [ -x "$1" ] ;;
    *) command -v "$1" >/dev/null 2>&1 ;;
  esac
}

install_oci_runtime() {
  # Do not opt existing deployments or retained releases out of pull support.
  # A fresh upload-only host keeps its choice across unattended refreshes.
  registry_setting=/usr/local/libexec/tako/registry-pulls
  if [ -z "${TAKO_REGISTRY_PULLS:-}" ] && [ -f "$registry_setting" ]; then
    IFS= read -r TAKO_REGISTRY_PULLS < "$registry_setting"
  fi
  case "${TAKO_REGISTRY_PULLS:=1}" in
    1) ;;
    0)
      if [ "$(cat "$registry_setting" 2>/dev/null || true)" != 0 ] &&
         { [ -e /usr/local/libexec/tako/install-settings ] || [ -e "$TAKO_HOME/apps" ]; }; then
        echo "error: TAKO_REGISTRY_PULLS=0 requires a fresh upload-only server" >&2
        exit 1
      fi
      ;;
    *) echo "error: TAKO_REGISTRY_PULLS must be 0 or 1" >&2; exit 1 ;;
  esac
  if [ "$TAKO_REGISTRY_PULLS" = 1 ] && ! need_cmd /usr/bin/skopeo; then
    set -- "$@" skopeo
  fi
  if ! need_cmd slirp4netns; then set -- "$@" slirp4netns; fi
  if ! need_cmd /usr/bin/bwrap; then set -- "$@" bubblewrap; fi
  if ! need_cmd /usr/bin/unshare || ! need_cmd runuser; then
    set -- "$@" util-linux
  fi
  for helper in netavark aardvark-dns; do
    if ! oci_network_program "$helper" >/dev/null; then
      set -- "$@" "$helper"
    fi
  done
  if need_cmd apt-get; then
    if ! need_cmd newuidmap || ! need_cmd newgidmap; then set -- "$@" uidmap; fi
    if ! need_cmd useradd || ! need_cmd groupadd || ! need_cmd usermod; then set -- "$@" passwd; fi
  elif ! need_cmd newuidmap || ! need_cmd newgidmap || ! need_cmd useradd || ! need_cmd groupadd || ! need_cmd usermod; then
    if need_cmd dnf || need_cmd yum; then set -- "$@" shadow-utils
    else set -- "$@" shadow
    fi
  fi
  if need_cmd apt-get && [ ! -e /usr/lib/systemd/user/dbus.socket ]; then
    set -- "$@" dbus-user-session
  fi
  if [ "$#" -gt 0 ]; then install_pkgs "$@"; fi
  if [ "$TAKO_REGISTRY_PULLS" = 1 ] && ! need_cmd /usr/bin/skopeo; then
    echo "error: registry pulls require /usr/bin/skopeo" >&2
    exit 1
  fi
  for dependency in slirp4netns /usr/bin/bwrap newuidmap newgidmap /usr/bin/unshare runuser; do
    need_cmd "$dependency" || { echo "error: missing rootless runtime dependency: $dependency" >&2; exit 1; }
  done
  # Older helpers lack nftables isolation. Check before replacing the proxy.
  if ! oci_network_program aardvark-dns >/dev/null; then
    echo "error: missing aardvark-dns" >&2
    exit 1
  fi
  if ! netavark_path=$(oci_network_program netavark) ||
     ! "$netavark_path" --version | awk '
       $2 ~ /^[0-9]+[.][0-9]+[.]/ {
         split($2, version, "[.]")
         ok = version[1] > 1 || (version[1] == 1 && version[2] >= 10)
       }
       END { exit !ok }'; then
    echo "error: install Netavark 1.10 or newer for nftables network isolation" >&2
    exit 1
  fi
  if ! /usr/bin/unshare --help | grep -q -- '--map-auto'; then
    echo "error: install util-linux with unshare --map-auto support" >&2
    exit 1
  fi
  if [ "$SERVICE_MANAGER" = systemd ]; then
    for dependency in /usr/bin/systemd-run loginctl; do
      need_cmd "$dependency" || { echo "error: missing $dependency" >&2; exit 1; }
    done
    if [ ! -c /dev/net/tun ] || [ ! -f /sys/fs/cgroup/cgroup.controllers ]; then
      echo "error: Tako requires /dev/net/tun and cgroup v2" >&2
      exit 1
    fi
  fi
}

# The standalone CI runtime uses only the OCI dependencies above. A server
# install adds host tools to the same package transaction, before replacing files.
install_server_dependencies() {
  set --
  if ! need_cmd curl && { [ -n "${console_requested:-}" ] || ! need_cmd wget; }; then set -- curl; fi
  if ! need_cmd sha256sum; then set -- "$@" coreutils; fi
  for tool in tar unzip zstd; do
    if ! need_cmd "$tool"; then set -- "$@" "$tool"; fi
  done
  # Hosted archives and signed Console reporting both require OpenSSL.
  case "${console_requested:-}:${TAKO_SERVER_URL:-}" in
    :file://*) ;;
    *) if ! need_cmd openssl; then set -- "$@" openssl; fi ;;
  esac
  if ! need_cmd pkcheck; then
    if need_cmd apt-get; then set -- "$@" polkitd
    else set -- "$@" polkit
    fi
  fi
  if ! need_cmd wg; then set -- "$@" wireguard-tools; fi
  if ! need_cmd nft; then set -- "$@" nftables; fi
  if ! need_cmd ip; then
    if need_cmd dnf || need_cmd yum; then set -- "$@" iproute
    else set -- "$@" iproute2
    fi
  fi
  if ! need_cmd /usr/sbin/sshd || ! need_cmd ssh-keygen; then
    if need_cmd pacman; then set -- "$@" openssh
    else set -- "$@" openssh-server
    fi
  fi
  install_oci_runtime "$@"
  for tool in tar unzip zstd sha256sum useradd groupadd usermod wg ip nft /usr/sbin/sshd ssh-keygen; do
    need_cmd "$tool" || { echo "error: missing server dependency: $tool" >&2; exit 1; }
  done
}

install_pkgs() {
  if need_cmd apt-get; then
    apt-get update -y
    apt-get install -y --no-install-recommends "$@"
  elif need_cmd dnf; then
    dnf install -y --setopt=install_weak_deps=False "$@"
  elif need_cmd yum; then
    yum install -y "$@"
  elif need_cmd pacman; then
    pacman -Sy --noconfirm "$@"
  elif need_cmd zypper; then
    zypper --non-interactive install "$@"
  else
    echo "error: unsupported package manager; install these packages manually: $*" >&2
    exit 1
  fi
}

# Search in the same order as the runtime. Some distributions keep both
# standalone networking programs under a shared package directory.
oci_network_program() {
  for dir in /usr/lib/podman /usr/libexec/podman /usr/bin /usr/local/bin; do
    if need_cmd "$dir/$1"; then printf '%s\n' "$dir/$1"; return 0; fi
  done
  return 1
}

# Pin the upstream release by architecture. Signed Tako release archives
# include this executable. Source builds and isolated fixtures use the same
# digest and can pre-stage it for a subsequent offline refresh.
install_umoci() (
  case "$1" in
    x86_64|amd64)
      platform=amd64
      hash=b51c267ec394499e42c6fde47f240b7b7dba57ea49df0b5acd304378b82a3b71 ;;
    aarch64|arm64)
      platform=arm64
      hash=5cfd17f2e7a4bcf9ed67ea1b955ca893d200349b9ce6a3d3707dba415f458a1f ;;
    *) echo "error: unsupported umoci architecture $1" >&2; exit 1 ;;
  esac
  source_file=$2
  target=$3
  if [ -f "$target" ] && [ ! -L "$target" ] && [ -x "$target" ] &&
     printf '%s  %s\n' "$hash" "$target" | sha256sum -c --status; then
    exit 0
  fi
  if [ ! -f "$source_file" ]; then
    source_file="$(mktemp)"
    trap 'rm -f "$source_file"' EXIT
    url="https://github.com/opencontainers/umoci/releases/download/v0.6.0/umoci.linux.$platform"
    if command -v curl >/dev/null 2>&1; then
      curl --proto '=https' --proto-redir '=https' --retry 3 -fsSL "$url" -o "$source_file"
    else
      wget --https-only -qO "$source_file" "$url"
    fi
  fi
  if ! printf '%s  %s\n' "$hash" "$source_file" | sha256sum -c --status; then
    echo "error: umoci checksum mismatch for $platform" >&2
    exit 1
  fi
  install -D -m 0755 "$source_file" "$target.new"
  mv -f "$target.new" "$target"
)

# Ubuntu restricts namespace creation and strips capabilities from bubblewrap
# children. Limit the exception to root-owned, service-group-only copies.
# Do not relax host-wide policy or replace the distribution's helper profiles.
runtime_apparmor_profile() {
  # The nsenter line stays so the generated profile remains byte-identical
  # during upgrades. New installs no longer copy that helper; existing hosts
  # keep it for a binary restored by rollback.
  cat <<'APPARMOR'
abi <abi/4.0>,
profile tako-runtime-unshare /usr/local/libexec/tako/userns/unshare flags=(unconfined) { userns, }
profile tako-runtime-nsenter /usr/local/libexec/tako/userns/nsenter flags=(unconfined) { userns, }
profile tako-runtime-bwrap /usr/local/libexec/tako/userns/bwrap flags=(unconfined) { userns, }
APPARMOR
}

install_runtime_userns_helpers() (
  restriction=/proc/sys/kernel/apparmor_restrict_unprivileged_userns
  [ -r "$restriction" ] && [ "$(cat "$restriction")" = 1 ] || exit 0
  root=/usr/local/libexec/tako/userns
  install -d -o root -g "$TAKO_USER" -m 0750 "$root"
  for program in unshare bwrap; do
    install -o root -g "$TAKO_USER" -m 0750 "/usr/bin/$program" "$root/$program.new"
    mv -f "$root/$program.new" "$root/$program"
  done
  # A container's host owns the AppArmor policy. Never change that policy
  # from inside a fixture. The E2E runner loads this profile on its own host.
  if [ ! -f /.dockerenv ]; then
    profile=/etc/apparmor.d/tako-runtime
    if [ -L "$profile" ] || { [ -e "$profile" ] && ! runtime_apparmor_profile | cmp -s - "$profile"; }; then
      echo "error: refusing to replace another AppArmor profile at $profile" >&2
      exit 1
    fi
    runtime_apparmor_profile | install -m 0644 /dev/stdin "$profile"
    apparmor_parser -r "$profile"
    touch /usr/local/libexec/tako/runtime-apparmor-owner
  fi
)

verify_oci_subids() {
  # useradd --add-subids-for-system handles fresh accounts. Never rewrite
  # existing mappings, which can change the ownership of persistent volumes.
  for file in /etc/subuid /etc/subgid; do
    if ! awk -F: -v user="$TAKO_USER" -v uid="$(id -u "$TAKO_USER")" '
      ($1 == user || $1 == uid) && $2 > 0 { total += $3 }
      END { exit (total < 65536) }' "$file"; then
      echo "error: allocate at least 65536 subordinate IDs for $TAKO_USER in $file and rerun the installer" >&2
      exit 1
    fi
  done
}

verify_runtime_libraries() {
  need_cmd ldd || return 0
  missing="$(ldd "$1" 2>&1 | awk '
    /not found/ { print $1 }
    /Error loading shared library/ { sub(/:$/, "", $5); print $5 }
  ')"
  if [ -n "$missing" ]; then
    echo "error: ${1##*/} is missing runtime libraries:" >&2
    printf '%s\n' "$missing" >&2
    echo "Install the missing packages, then rerun the installer." >&2
    exit 1
  fi
}

detect_libc() {
  if need_cmd ldd; then
    ldd_out="$(ldd --version 2>&1 || true)"
    ldd_lower="$(printf "%s" "$ldd_out" | tr '[:upper:]' '[:lower:]')"
    if printf "%s" "$ldd_lower" | grep -q "musl"; then
      echo "musl"
      return
    fi
    if printf "%s" "$ldd_lower" | grep -Eq "glibc|gnu libc|gnu c library"; then
      echo "glibc"
      return
    fi
  fi

  if need_cmd getconf && getconf GNU_LIBC_VERSION >/dev/null 2>&1; then
    echo "glibc"
    return
  fi

  if ls /lib/ld-musl-*.so.1 /usr/lib/ld-musl-*.so.1 >/dev/null 2>&1; then
    echo "musl"
    return
  fi

  if ls /lib/*-linux-gnu/libc.so.6 /usr/lib/*-linux-gnu/libc.so.6 >/dev/null 2>&1; then
    echo "glibc"
    return
  fi

  echo "unknown"
}
