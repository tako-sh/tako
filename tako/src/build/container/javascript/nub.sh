# Download only the target binary. Verify the pinned npm tarball before
# extracting it, without running any npm lifecycle scripts.
version=0.11.5
case "$TARGETARCH" in
  amd64)
    arch=x64
    digest=06f2f64406fd6e33e18ae598bc252aa5fbc9c17ccd5afeb64c0f91e80c2ad56251fe07c6b1a56f00da54302992f5be6faa857b532864446274b63635cef49611
    ;;
  arm64)
    arch=arm64
    digest=ba149ae5a6e0b2b4f40cc9c947025e09fee180f9b9602dc882865bdca33871d71ad4a23041efbb512f5274de04484aba79bb41b1e3b164d036d6e5e788202176
    ;;
  *) echo "Unsupported Nub architecture: $TARGETARCH" >&2; exit 1 ;;
esac
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
archive=$(npm pack --cache="$tmp/cache" --ignore-scripts --no-update-notifier --silent "@nubjs/nub-linux-$arch@$version")
printf '%s  %s\n' "$digest" "$archive" | sha512sum -c -
tar -xOzf "$archive" package/bin/nub > /usr/local/bin/nub
chmod 755 /usr/local/bin/nub
