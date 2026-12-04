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
MLDSA_PEM = '-----BEGIN PUBLIC KEY-----\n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\nCA0zE5yl\n-----END PUBLIC KEY-----\n\n'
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
