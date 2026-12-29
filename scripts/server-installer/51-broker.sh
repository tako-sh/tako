# Only the snapshot client is a host tool. The server is a pinned OCI task.
install_broker_tools() (
  set -eu
  case "$1" in
    x86_64|amd64)
      platform=amd64
      cli_archive=9dddf92072bba154c11a08165718fb6ee42af1f25ce4f1bb284d2fc141abcff2
      cli_hash=857671d469f38130c956bcff98edccb9392bb226cfc77bade241d328291958a3 ;;
    aarch64|arm64)
      platform=arm64
      cli_archive=7ecb342d66e67eb236d634cd8e9741ab69c53063dc0020e7e4cde05669533404
      cli_hash=acfeefc17b49c26879e6a557262071f6283463b6e8dd25b46980f82797d39121 ;;
    *) echo "error: unsupported broker architecture $1" >&2; exit 1 ;;
  esac
  verify_tool() {
    [ -f "$2" ] && [ ! -L "$2" ] &&
      printf '%s  %s\n' "$1" "$2" | sha256sum -c --status
  }
  target="$3/nats"
  binary="$2/nats"
  release="nats-0.5.2-linux-$platform"
  url="https://github.com/nats-io/natscli/releases/download/v0.5.2/$release.zip"
  if [ -x "$target" ] && verify_tool "$cli_hash" "$target"; then exit 0; fi
  if [ ! -e "$binary" ]; then
    payload="$(mktemp "$2/broker.XXXXXXXX")"
    if command -v curl >/dev/null 2>&1; then
      curl --proto '=https' --proto-redir '=https' --retry 3 -fsSL "$url" -o "$payload"
    else
      wget --https-only -qO "$payload" "$url"
    fi
    verify_tool "$cli_archive" "$payload" || { echo "error: invalid nats archive" >&2; exit 1; }
    unzip -p "$payload" "$release/nats" > "$binary"
  fi
  verify_tool "$cli_hash" "$binary" || { echo "error: invalid nats executable" >&2; exit 1; }
  install -D -m 0755 "$binary" "$target.new"
  mv -f "$target.new" "$target"
)
