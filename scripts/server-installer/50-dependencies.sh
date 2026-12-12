
install_podman_runtime() {
  # Minimal installations can omit the helpers recommended by Podman.
  set --
  if ! need_cmd podman; then set -- "$@" podman; fi
  if ! need_cmd crun; then set -- "$@" crun; fi
  podman_network_helper=pasta
  if podman_needs_slirp4netns; then
    podman_network_helper=slirp4netns
    if ! need_cmd slirp4netns; then set -- "$@" slirp4netns; fi
  elif ! need_cmd pasta; then
    set -- "$@" passt
  fi
  for helper in netavark aardvark-dns; do
    if ! need_cmd "$helper" && [ ! -x "/usr/libexec/podman/$helper" ] && [ ! -x "/usr/lib/podman/$helper" ]; then
      set -- "$@" "$helper"
    fi
  done
  if ! need_cmd newuidmap || ! need_cmd newgidmap; then
    if need_cmd apt-get; then set -- "$@" uidmap
    elif need_cmd dnf || need_cmd yum; then set -- "$@" shadow-utils
    else set -- "$@" shadow
    fi
  fi
  if need_cmd apt-get && [ "$SERVICE_MANAGER" = systemd ] && [ ! -e /usr/lib/systemd/user/dbus.socket ]; then
    set -- "$@" dbus-user-session
  fi
  if [ "$SERVICE_MANAGER" = systemd ] && ! need_cmd runuser; then set -- "$@" util-linux; fi
  if [ "$#" -gt 0 ]; then install_pkgs "$@"; fi
  if [ "$SERVICE_MANAGER" = systemd ]; then
    for dependency in systemd-run runuser; do
      need_cmd "$dependency" || { echo "error: missing rootless Podman dependency: $dependency" >&2; exit 1; }
    done
  fi
  for dependency in podman crun "$podman_network_helper" newuidmap newgidmap; do
    need_cmd "$dependency" || { echo "error: missing rootless Podman dependency: $dependency" >&2; exit 1; }
  done
  if ! podman --version | awk '$1 == "podman" && $2 == "version" && int($3) >= 5 { found=1 } END { exit !found }'; then
    echo "error: rootless application networking requires Podman 5 or newer" >&2
    exit 1
  fi
}

# Ubuntu 26.04's AppArmor profile prevents Podman from sending SIGTERM to
# pasta when the last bridge user exits (https://bugs.launchpad.net/bugs/2154379).
# Keep AppArmor intact and select Podman's other rootless network helper.
podman_needs_slirp4netns() {
  [ -r /etc/os-release ] && (
    . /etc/os-release
    [ "${ID:-}:${VERSION_ID:-}" = ubuntu:26.04 ]
  )
}

podman_network_config() {
  printf '%s\n' '# Managed by Tako' '[network]' 'default_rootless_network_cmd = "slirp4netns"'
}

configure_podman_network() {
  podman_needs_slirp4netns || return 0
  # Podman reads this UID's defaults before its user configuration. Existing
  # service account overrides still win, including for direct SSH commands.
  podman_conf="$1/60-tako-network.conf"
  if [ -L "$podman_conf" ] || [ -e "$podman_conf" ]; then
    if [ -L "$podman_conf" ] || [ ! -f "$podman_conf" ] ||
        ! podman_network_config | cmp -s - "$podman_conf"; then
      echo "error: refusing to overwrite existing $podman_conf" >&2
      exit 1
    fi
    return 0
  fi
  podman_network_config | install -D -m 0644 /dev/stdin "$podman_conf"
}

verify_podman_subids() {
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

missing_runtime_libraries() {
  _bin="$1"
  if ! need_cmd ldd; then
    return
  fi

  ldd "$_bin" 2>&1 | awk '
    /not found/ { print $1 }
    /Error loading shared library/ {
      lib = $5
      sub(/:$/, "", lib)
      print lib
    }
  ' || true
}

verify_tako_server_runtime_deps() {
  if ! need_cmd ldd; then
    return
  fi

  missing="$(missing_runtime_libraries /usr/local/bin/tako-server)"
  if [ -n "$missing" ]; then
    echo "error: tako-server is missing runtime libraries:" >&2
    printf '%s\n' "$missing" >&2
    echo "Install the missing packages, then rerun the installer." >&2
    exit 1
  fi
}

tako_home_dir() {
  _home=""
  if need_cmd getent; then
    _home="$(getent passwd "$TAKO_USER" 2>/dev/null | awk -F: '{print $6}' || true)"
  fi
  if [ -z "$_home" ]; then
    _home="$(awk -F: -v u="$TAKO_USER" '$1==u {print $6}' /etc/passwd 2>/dev/null || true)"
  fi
  if [ -z "$_home" ]; then
    _home="/home/$TAKO_USER"
  fi
  printf '%s' "$_home"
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
