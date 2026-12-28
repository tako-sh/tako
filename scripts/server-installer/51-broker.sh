# Keep the managed broker independent of any system NATS installation.
# A pre-staged binary is checked against the same pin as a downloaded one.
install_broker_tools() (
  set -eu
  case "$1" in
    x86_64|amd64)
      platform=amd64
      server_archive=f18e89a0646174fef4eae3ba9f6e8bec96f277657f089f1c2e6b51d3f37b9d85
      server_hash=4ef06dde54af54896b9ea41baf3a1a72ff45ef7de4f345ea73e7d9f987086e7c
      cli_archive=9dddf92072bba154c11a08165718fb6ee42af1f25ce4f1bb284d2fc141abcff2
      cli_hash=857671d469f38130c956bcff98edccb9392bb226cfc77bade241d328291958a3 ;;
    aarch64|arm64)
      platform=arm64
      server_archive=8ce448e40add804c5ed7be3fffe6d0e821d62afe4206c3241dad5c1266434d93
      server_hash=abd2b2b1086993e1e36dfa50a666745603c99e5911e89fe834b8b451d4b047b2
      cli_archive=7ecb342d66e67eb236d634cd8e9741ab69c53063dc0020e7e4cde05669533404
      cli_hash=acfeefc17b49c26879e6a557262071f6283463b6e8dd25b46980f82797d39121 ;;
    *) echo "error: unsupported broker architecture $1" >&2; exit 1 ;;
  esac
  verify_tool() {
    [ -f "$2" ] && [ ! -L "$2" ] &&
      printf '%s  %s\n' "$1" "$2" | sha256sum -c --status
  }
  for name in nats-server nats; do
    target="$3/$name"
    binary="$2/$name"
    case "$name" in
      nats-server)
        hash=$server_hash
        archive=$server_archive
        release="nats-server-v2.15.4-linux-$platform"
        url="https://github.com/nats-io/nats-server/releases/download/v2.15.4/$release.tar.gz" ;;
      nats)
        hash=$cli_hash
        archive=$cli_archive
        release="nats-0.5.2-linux-$platform"
        url="https://github.com/nats-io/natscli/releases/download/v0.5.2/$release.zip" ;;
    esac
    if [ -x "$target" ] && verify_tool "$hash" "$target"; then continue; fi
    if [ ! -e "$binary" ]; then
      payload="$(mktemp "$2/broker.XXXXXXXX")"
      if command -v curl >/dev/null 2>&1; then
        curl --proto '=https' --proto-redir '=https' --retry 3 -fsSL "$url" -o "$payload"
      else
        wget --https-only -qO "$payload" "$url"
      fi
      verify_tool "$archive" "$payload" || { echo "error: invalid $name archive" >&2; exit 1; }
      case "$name" in
        nats-server) tar -xOzf "$payload" "$release/$name" > "$binary" ;;
        nats) unzip -p "$payload" "$release/$name" > "$binary" ;;
      esac
    fi
    verify_tool "$hash" "$binary" || { echo "error: invalid $name executable" >&2; exit 1; }
    install -D -m 0755 "$binary" "$target.new"
    mv -f "$target.new" "$target"
  done
)

