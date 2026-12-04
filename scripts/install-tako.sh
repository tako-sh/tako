#!/bin/sh
set -eu

# Tako CLI installer (POSIX sh)
#
# Usage:
#   curl -fsSL https://tako.sh/install.sh | sh
#
# What it does:
# - downloads and installs `tako`, `tako-dev-server`, and `tako-dev-proxy` for your OS/architecture
# - verifies the release archive with its SHA-256 checksum before extraction
# - supports Apple Silicon and Intel on macOS
# - on macOS, verifies `Tako.app`, installs it, and symlinks `tako` to the signed CLI inside it
# - installs binaries to ~/.local/bin by default
#
# Optional env vars:
#   TAKO_INSTALL_DIR        default: $HOME/.local/bin
#   TAKO_MACOS_APP_DIR      default: $HOME/Applications
#   TAKO_URL                override archive URL (.tar.gz; optional)
#   TAKO_DOWNLOAD_BASE_URL  override release download base URL (optional)
#   TAKO_ALLOW_INSECURE_DOWNLOAD_BASE
#                           default: unset
#                           set 1/true/yes/on to allow non-HTTPS download overrides for local testing
#   TAKO_REPO_OWNER         default: tako-sh
#   TAKO_REPO_NAME          default: tako
#   TAKO_RELEASE_TAG        default: latest
#   GH_TOKEN/GITHUB_TOKEN   optional GitHub token for release downloads

need_cmd() { command -v "$1" >/dev/null 2>&1; }

github_auth_header() {
  url="$1"
  case "$url" in
    https://github.com/*|https://api.github.com/*|https://raw.githubusercontent.com/*)
      github_token="${GH_TOKEN:-${GITHUB_TOKEN:-}}"
      if [ -n "$github_token" ]; then
        printf 'Authorization: Bearer %s\n' "$github_token"
      fi
      ;;
  esac
}

download_file() {
  src="$1"
  dest="$2"
  auth_header="$(github_auth_header "$src")"
  if need_cmd curl; then
    if [ -n "$auth_header" ]; then
      curl -fsSL -H "$auth_header" "$src" -o "$dest"
    else
      curl -fsSL "$src" -o "$dest"
    fi
  else
    if [ -n "$auth_header" ]; then
      wget --header="$auth_header" -qO "$dest" "$src"
    else
      wget -qO "$dest" "$src"
    fi
  fi
}

download_stdout() {
  url="$1"
  auth_header="$(github_auth_header "$url")"
  if need_cmd curl; then
    if [ -n "$auth_header" ]; then
      curl -fsSL -H "$auth_header" "$url"
    else
      curl -fsSL "$url"
    fi
  else
    if [ -n "$auth_header" ]; then
      wget --header="$auth_header" -qO- "$url"
    else
      wget -qO- "$url"
    fi
  fi
}

# BEGIN GENERATED RELEASE VERIFIER
verify_release_checksum() {
  manifest="$1" rsa_signature="$2" pq_signature="$3" artifact="$4"
  python3 -I - "$manifest" "$rsa_signature" "$pq_signature" "$artifact" <<'TAKO_RELEASE_VERIFIER_PY'
#!/usr/bin/env python3
"""Verify release checksums with both independent RSA and ML-DSA-65 roots.

Embedded in the standalone installers by build-server-installer.py. PyCryptodome
4.2.0 uses mldsa-native; its wheel is SHA-256 pinned before any code is loaded.
Nothing is installed into the user's Python environment. Initial trust is the
installer itself, just as the installed CLI embeds these same public roots.
"""
import hashlib
import io
import platform
import re
import sys
import tempfile
import urllib.request
import zipfile
from pathlib import Path

RSA_PEM = '-----BEGIN PUBLIC KEY-----\nMIIBojANBgkqhkiG9w0BAQEFAAOCAY8AMIIBigKCAYEAuSti08sNCTG7S1oGDSB3\nvThbzAfQQzGq+wQjVkjN1VEPFk21eWqYMEAN2jU3FhTZDrsfl5iEMv1NsE6bimjd\nLN3UtdvqnxdF08wlCmbu4tO7thJE4CNY1uY4qHjI1aqBSozJ92x8vkel1DZKUxG0\naK1YdrP0bqbuikK8f5wFgMGPO0sfSH5FKH7N0SseEoMZt1bGh7bL8G2EEDo91uEb\nw0OcbZGhZ/G3Kbv9dBQAS16eEgH/d0ssruPjdsQbFD+hnywgiqC8lOro1cmr1bBN\nd+Q7l60r6e3Y4kmH3OCqRzmIcKnv+6Piot9YHqMxptd6BuiE6x72w9j2loOLnB5j\nytknLq3YykchWrbwLYqVspjN6FcqPZgI6bIEhsaFLRD6tjTqYBmEHcpLk//26p7a\n1/r22DyKdHO3/GS0L2sYVKkD/7R9N5QfnRd3erbx7je0pzDDe/x31h4X7vGgjCTy\nxm4tDiIHBg92bd3+ag9qnvulBH1uEb2i+grxFYefUkKpAgMBAAE=\n-----END PUBLIC KEY-----\n'
MLDSA_PEM = '-----BEGIN PUBLIC KEY-----\nMIIHsjALBglghkgBZQMEAxIDggehAKCtnV63V3tew/vywifXv77bgRA1CkVJOC0R\n0ioKkkcHa61J8i141YRuJyp4SeINS2qNU7b/9grag8rM3H0+tjQxmT11Ux7p4Hek\nHNhIc2fvkBw95oxKcdav+5Q9IO4fPrpTrff3nkdt3DGxV0Tx1DnxSvyLqaGeP1T4\nJNWv16NJ49hroSg47iR89EqqylPAKyxS18rTqUbq28v6/yvzXlJqe4H0IOfIPe4S\nYw54Pf6XNSh6WtjHD7Qe1KEL10xNbsnot+aMYFre5smS4Q5ucZFtRQCSxcQSoIXE\nk4VQH6lRayCNPqBANssP9ld+pdx4ickHhDHEvo9sJ3RxPseGVql+xupd6ad9FFpQ\nTimRNzpopowSzVxCP57iQGAEXAY5NuBpnClO7nGr+kpqqqSpM8kknLOWNvYU2Va4\nbtKAODCd1aLDtFzmtYCyQqx/xRDnVesQMw7nOCQ30mupeS4p7ePeRpKgzPZAV4vJ\nMShaZ3aDIXHFtS/cx+/uVoWuPuiIAbyfsiXdgkops8LkrakM6yy7TvccYmbM5KL+\n3gWaZcQOdyVIVqiE6clriIuCRKY+F4AVNLhdLfPeMRY+8NQYVBKGGLSb6g48bpid\nwAquzACpKhZeHE85u1PVOJEn3aedKwsMPue/qv9xANh202cY9XeBf2g8I3Ezz4+w\nQFk6pWd1iS/b3Fh8J0vkOThlIj2c9QobPHa/RLIlvH3SiDtWFOp+m/ProQ2z/moj\n2hSrvcf0KLYq7IpZErp7jKf2e1PD2Kitx8zzdn6k7+bay4HTHs5CDZ8oOvIyQifn\n1t3xCTVEsgPH1Fb2qhRjJHkQ4X6o0PwiVzu6dKe6dmodf1mtPmYGmLP1/04wicjd\nPlnQW2tQyfDPTj+v+cb2ZgWdvBC89elDsyDhIOYhazZ+5fqtUJRfW/wG26S6kZ0T\nPbJJG9kk8VHk+gjEKF6XFb1VAVVXrRVx4MoVMnz2oA2VYIpriKNmpHg/ZgUe4rJJ\nm6Y+Jlg6EKu13HA1Pl3snjCwPYHVazMQA06AR73GBfYJlgNnUQaCG7UtPLSHW+GP\na4HZwlwdyBwkEvLh6V5+8hMdkLEIy4vrvic+TwMyirAmTgvz640IKkqL0yOUqLPH\nnb7IhM1Vkm7wA52Cw2H8TQYZdBDGaf0KrspJUdiRJXffpqWGttRXLgGGFMS3jZR3\nGl43TR691xjDWmJFHVkt6/tkc9XrFCDfNuMh5ya/8peraq+ahNIT7qlT0t3B6nil\n7TEKWtDtasfT4oxA8nM0EotIHlnaWpUV7Ztv4p4KV+tN8heoPf5E5o0VaM/y5PDf\ncAignq1DT/eIy8fVC4IwC0B/h4i/xBeFqKYIKrcnnDgnJ9zuNNtpbCXy7SOFOFLH\n3ag4t3HCj015FDHukpkqf7lD9Kd/0rFxfdRADASgtdEP1l1r2a7RzoRYvbPi5Jtx\n+TGQb9/AUcRWLYmhYFtOuCOfeflDsJ/+usAXsW+7SyFD5QlYrSNsJb/lMaC4Hbje\nhjcBzb74yp4ejnQfKbKhvnrAZWeiIkzdvGtUv3ZxmmZ3CmdD1Zu8gfmC2E5XsDYI\niCC8rhFKcSl0uKMl93+AU/Xp2neLh6rQ2Ubbp0fIC+xaNT2wr8LWl9kDt5Jru1y0\n1bge+dTHnBMUun8rMtKQzqfUVbPF/xCzMXWcdkxWe7+keUnk1N+d2C2OLcsnhBPf\nvMq5Tz2Tjqsnam9HPubkc3ML85uVVbZRFxC6IfCmbikQSaXwt2C8dY+UDwNU2Ftw\nuDzXky91kHBuJq0jnkpq3Vm47HVJQ+tm3XzO56QsBSwSpksSZYyp1CI3vD/wa8B8\nQgbIJ/vN/LhZvJR0D8lzJXNm61eufcu+J1rOhEhphAF9LGLRqx9ClWI7s2fS6SiH\nMbxd1PB0ykDTKxJNa0Tclt1RxtuY/RW9zdhxJGpBzK8duTJR1zwTZ3NuBWR5vGKG\nPYlY2kLHZz/EdDQ6AGfft/4lbvKFlVazRcC59nvLl/W0whny17KX5aNBq9wcCrSY\n+mg+/lRXwiV1tkyK+OMzpVYLIVt4QVdOljQ+IutwPY+gpE//Qf+YOy8u07roAsGe\nRqa/cnAyRIOHBZbWb6ekKHz+ldJbjFPQJHv07fA2kUU0MpMkVMt/Rucl4sgRG0HV\n+rEZwJplJnVUt28g1TxUV3sm4RXqzYJol0bncAo/GsEd4zssZ0g9v0iJe4PxJcod\nn3ZqthvhzVtijYyTS7t17KbQjVcxON8Magh43YthwZgaMhgwMtDfV1Iy+xO7M/+M\nnncd834go28KyO96IV9heh2VXfpIUgQd28g0muemWzyk9vEYWsexy4MYEg4o1r3G\ntby7hU0AUge3wUuVu62pzdN5KBbd/r6qXim1mL3zzwkELbL7xNUwI/LwQLIUP7lc\nXvNmI0oAJ45+i4xLdBFFDpaNQ6mSu0L0ExE8XZnR9k0iXe7CVUNVZ45jGrrRVAGM\nkgOkkz1sohijXqWau69eIKDeI7vfeROnrpYmyLABl+xgiL71g61OXTb+2LSbICzG\nuVdRqVLjO2k4SlIP+l8H7N+h4XmX6jReBWISLgS8GInLZUYkXX30a5EMgv+DJmkY\nCA0zE5yl\n-----END PUBLIC KEY-----\n\n'
WHEELS = {'linux-x86_64': ('https://files.pythonhosted.org/packages/18/88/33df6b1176b63aed427745696d88ed38f7877104cf0f6004ee9ad600f897/pycryptodome-4.2.0-cp39-abi3-manylinux2014_x86_64.manylinux_2_17_x86_64.whl', '76777686de3a354c41710727988c2284448d5db9bd82e5ddb9a9b6710d17d9df'), 'linux-aarch64': ('https://files.pythonhosted.org/packages/1a/82/693940a8e4a20c3db91050480429daf39c818be3c7ec59f992ded4567ce6/pycryptodome-4.2.0-cp39-abi3-manylinux2014_aarch64.manylinux_2_17_aarch64.whl', 'f6f30a457bd83a3074747d11bcb95375397a2e9b9a6b9179ab001e0cdd8ed0c5'), 'darwin': ('https://files.pythonhosted.org/packages/41/4c/954a9a1451f7bcc89d66db39bf6499ef5701e8ff35b6c898c659a7ec8546/pycryptodome-4.2.0-cp39-abi3-macosx_10_9_universal2.whl', '3e430168f767ecec60c1f850df4abbd0b9f94786b9cc8041a00e976f6d5190c6')}


def read_bounded(path, limit):
    with open(path, 'rb') as stream:
        data = stream.read(limit + 1)
    if len(data) > limit:
        raise ValueError('release verification input too large')
    return data


def load_crypto(directory):
    if sys.version_info < (3, 9) or sys.implementation.name != 'cpython':
        raise ValueError('release verification requires CPython 3.9 or newer')
    machine = {'arm64': 'aarch64', 'AMD64': 'x86_64'}.get(platform.machine(), platform.machine())
    target = 'darwin' if sys.platform == 'darwin' else f'{sys.platform}-{machine}'
    if target not in WHEELS:
        raise ValueError('release verification is unavailable for this platform')
    url, expected = WHEELS[target]
    with urllib.request.urlopen(url, timeout=30) as response:
        wheel = response.read(4 * 1024 * 1024 + 1)
    if hashlib.sha256(wheel).hexdigest() != expected:
        raise ValueError('release verifier dependency checksum mismatch')
    with zipfile.ZipFile(io.BytesIO(wheel)) as archive:
        archive.extractall(directory)
    # The callers run with -I. Never import an ambient Crypto installation.
    sys.path.insert(0, str(directory))


def verify(manifest, rsa_signature, pq_signature, name, rsa_pem=RSA_PEM, pq_pem=MLDSA_PEM):
    from Crypto.Hash import SHA256
    from Crypto.PublicKey import RSA, MLDSA
    from Crypto.Signature import pkcs1_15, mldsa
    if len(manifest) > 65536 or len(rsa_signature) != 384 or len(pq_signature) != 3309:
        raise ValueError('invalid release signature or manifest size')
    pkcs1_15.new(RSA.import_key(rsa_pem)).verify(SHA256.new(manifest), rsa_signature)
    key = MLDSA.import_key(pq_pem)
    if key.param_set != MLDSA.ML_DSA_65:
        raise ValueError('wrong release signature algorithm')
    mldsa.new(key).verify(manifest, pq_signature)
    entries = {}
    for line in manifest.decode('ascii').splitlines():
        match = re.fullmatch(r'([0-9a-f]{64})  ([a-zA-Z0-9._-]+)', line)
        if not match or match[2] in entries:
            raise ValueError('invalid or duplicate release checksum entry')
        entries[match[2]] = match[1]
    if name not in entries:
        raise ValueError('release checksum does not name the requested artifact')
    return entries[name]


def main():
    if len(sys.argv) != 5:
        raise ValueError('expected checksum, RSA signature, ML-DSA signature and artifact name')
    manifest, rsa, pq, name = sys.argv[1:]
    with tempfile.TemporaryDirectory(prefix='tako-verify-') as directory:
        load_crypto(Path(directory))
        print(verify(read_bounded(manifest, 65536), read_bounded(rsa, 384),
                     read_bounded(pq, 3309), name))


if __name__ == '__main__':
    try:
        main()
    except Exception as error:
        print(f'error: release signature verification failed: {error}', file=sys.stderr)
        sys.exit(1)
TAKO_RELEASE_VERIFIER_PY
}
# END GENERATED RELEASE VERIFIER

verify_macos_signature() {
  path="$1"
  if [ "$os" != "darwin" ]; then
    return 0
  fi
  if ! need_cmd codesign; then
    echo "error: codesign is required to verify macOS release artifacts" >&2
    exit 1
  fi
  codesign --verify --strict "$path"
}

verify_macos_app_signature() {
  path="$1"
  if [ "$os" != "darwin" ]; then
    return 0
  fi
  if ! need_cmd codesign; then
    echo "error: codesign is required to verify macOS release artifacts" >&2
    exit 1
  fi
  codesign --verify --strict --deep "$path"
}

is_enabled() {
  case "${1:-}" in
    1|true|TRUE|yes|YES|on|ON)
      return 0
      ;;
    *)
      return 1
      ;;
  esac
}

require_secure_download_override() {
  value="$1"
  case "$value" in
    https://*|file://*)
      return 0
      ;;
  esac
  if is_enabled "${TAKO_ALLOW_INSECURE_DOWNLOAD_BASE:-}"; then
    echo "warning: using insecure download override '$value' for local testing" >&2
    return 0
  fi
  echo "error: insecure download override '$value' is not allowed; use https:// or set TAKO_ALLOW_INSECURE_DOWNLOAD_BASE=1 for local testing" >&2
  exit 1
}

if [ -z "${HOME:-}" ]; then
  echo "error: HOME is not set" >&2
  exit 1
fi

if ! need_cmd install; then
  echo "error: missing required command: install" >&2
  exit 1
fi

if ! need_cmd curl && ! need_cmd wget; then
  echo "error: missing downloader (need curl or wget)" >&2
  exit 1
fi
if ! need_cmd tar; then
  echo "error: missing required command: tar" >&2
  exit 1
fi

TAKO_INSTALL_DIR="${TAKO_INSTALL_DIR:-$HOME/.local/bin}"
TAKO_MACOS_APP_DIR="${TAKO_MACOS_APP_DIR:-$HOME/Applications}"
TAKO_DOWNLOAD_BASE_URL="${TAKO_DOWNLOAD_BASE_URL:-}"
TAKO_ALLOW_INSECURE_DOWNLOAD_BASE="${TAKO_ALLOW_INSECURE_DOWNLOAD_BASE:-}"
TAKO_REPO_OWNER="${TAKO_REPO_OWNER:-tako-sh}"
TAKO_REPO_NAME="${TAKO_REPO_NAME:-tako}"
TAKO_RELEASE_TAG="${TAKO_RELEASE_TAG:-latest}"

os_raw="$(uname -s)"
case "$os_raw" in
  Linux) os="linux" ;;
  Darwin) os="darwin" ;;
  *)
    echo "error: unsupported OS: $os_raw (supported: Linux, Darwin)" >&2
    exit 1
    ;;
esac

arch_raw="$(uname -m)"
case "$arch_raw" in
  x86_64|amd64) arch="x86_64" ;;
  aarch64|arm64) arch="aarch64" ;;
  *)
    echo "error: unsupported architecture: $arch_raw (supported: x86_64, aarch64)" >&2
    exit 1
    ;;
esac

download_url="${TAKO_URL:-}"
if [ -z "$download_url" ]; then
  download_base="$TAKO_DOWNLOAD_BASE_URL"
  if [ -z "$download_base" ]; then
    download_base="https://github.com/$TAKO_REPO_OWNER/$TAKO_REPO_NAME/releases/download/$TAKO_RELEASE_TAG"
  else
    require_secure_download_override "$download_base"
  fi
  download_url="$download_base/tako-$os-$arch.tar.gz"
else
  require_secure_download_override "$download_url"
fi
case "$download_url" in
  *.tar.gz) ;;
  *)
    echo "error: TAKO_URL must point to a .tar.gz archive" >&2
    exit 1
    ;;
esac
sha_url="${download_url}.sha256"

tmp_payload="$(mktemp)"
tmp_extract="$(mktemp -d)"
trap 'rm -f "$tmp_payload"; rm -rf "$tmp_extract"' EXIT

echo "Downloading tako CLI..."
download_file "$download_url" "$tmp_payload"

download_file "$sha_url" "$tmp_extract/checksum"
case "$download_url" in
  file://*) expected_sha="$(awk 'NR == 1 {print $1}' "$tmp_extract/checksum")" ;;
  *)
    download_file "$sha_url.sig" "$tmp_extract/checksum.sig"
    download_file "$sha_url.ml-dsa-65.sig" "$tmp_extract/checksum.ml-dsa-65.sig"
    expected_sha="$(verify_release_checksum "$tmp_extract/checksum" "$tmp_extract/checksum.sig" "$tmp_extract/checksum.ml-dsa-65.sig" "${download_url##*/}")"
    ;;
esac

if [ -z "$expected_sha" ]; then
  echo "error: SHA256 checksum unavailable for $sha_url" >&2
  exit 1
fi
if [ "${#expected_sha}" -ne 64 ]; then
  echo "error: invalid SHA256 checksum from $sha_url" >&2
  exit 1
fi
case "$expected_sha" in
  *[!0123456789abcdefABCDEF]*)
    echo "error: invalid SHA256 checksum from $sha_url" >&2
    exit 1
    ;;
esac

if need_cmd sha256sum; then
  actual="$(sha256sum "$tmp_payload" | awk '{print $1}')"
elif need_cmd shasum; then
  actual="$(shasum -a 256 "$tmp_payload" | awk '{print $1}')"
else
  echo "error: sha256 tool not found; cannot verify release archive" >&2
  exit 1
fi

if [ "$actual" != "$expected_sha" ]; then
  echo "error: sha256 mismatch (expected=$expected_sha actual=$actual)" >&2
  exit 1
fi

tar -xzf "$tmp_payload" -C "$tmp_extract"
tmp_tako_bin=""
tmp_tako_app=""
if [ "$os" = "darwin" ]; then
  tmp_tako_app="$(find "$tmp_extract" -type d -name Tako.app | head -n 1 || true)"
  if [ -z "$tmp_tako_app" ]; then
    echo "error: archive did not contain Tako.app" >&2
    exit 1
  fi
  tmp_tako_bin="$tmp_tako_app/Contents/MacOS/tako"
  verify_macos_app_signature "$tmp_tako_app"
  verify_macos_signature "$tmp_tako_bin"
else
  tmp_tako_bin="$(find "$tmp_extract" -type f -name tako | head -n 1 || true)"
  if [ -z "$tmp_tako_bin" ]; then
    echo "error: archive did not contain a tako binary" >&2
    exit 1
  fi
fi
tmp_dev_server_bin="$(find "$tmp_extract" -type f -name tako-dev-server | head -n 1 || true)"
if [ -z "$tmp_dev_server_bin" ]; then
  echo "error: archive did not contain a tako-dev-server binary" >&2
  exit 1
fi
tmp_dev_proxy_bin="$(find "$tmp_extract" -type f -name tako-dev-proxy | head -n 1 || true)"
if [ -z "$tmp_dev_proxy_bin" ]; then
  echo "error: archive did not contain a tako-dev-proxy binary" >&2
  exit 1
fi
verify_macos_signature "$tmp_dev_server_bin"
verify_macos_signature "$tmp_dev_proxy_bin"
mkdir -p "$TAKO_INSTALL_DIR"
target_tako="$TAKO_INSTALL_DIR/tako"
target_dev_server="$TAKO_INSTALL_DIR/tako-dev-server"
target_dev_proxy="$TAKO_INSTALL_DIR/tako-dev-proxy"
install -m 0755 "$tmp_dev_server_bin" "$target_dev_server"
install -m 0755 "$tmp_dev_proxy_bin" "$target_dev_proxy"

if [ "$os" = "darwin" ]; then
  target_tako_app="$TAKO_MACOS_APP_DIR/Tako.app"
  mkdir -p "$TAKO_MACOS_APP_DIR"
  rm -rf "$target_tako_app"
  if need_cmd ditto; then
    ditto "$tmp_tako_app" "$target_tako_app"
  else
    cp -R "$tmp_tako_app" "$target_tako_app"
  fi
  verify_macos_app_signature "$target_tako_app"
  verify_macos_signature "$target_tako_app/Contents/MacOS/tako"
  ln -sf "$target_tako_app/Contents/MacOS/tako" "$target_tako"
  echo "Installed Tako.app to $target_tako_app"
  echo "Installed tako to $target_tako"
else
  install -m 0755 "$tmp_tako_bin" "$target_tako"
  echo "Installed tako to $target_tako"
fi

case ":$PATH:" in
  *":$TAKO_INSTALL_DIR:"*) ;;
  *)
    echo "warning: '$TAKO_INSTALL_DIR' is not on PATH." >&2
    echo "warning: add it to your shell profile and restart your shell." >&2
    ;;
esac

echo "Run: tako --version"
