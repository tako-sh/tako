#!/usr/bin/env python3
"""Sign every published checksum with both independent release keys."""
import importlib.util
import os
import sys
import tempfile
from pathlib import Path

spec = importlib.util.spec_from_file_location('release_verifier', Path(__file__).with_name('release-verifier.py'))
verifier = importlib.util.module_from_spec(spec)
spec.loader.exec_module(verifier)


def sign(directory):
    from Crypto.Hash import SHA256
    from Crypto.PublicKey import RSA, MLDSA
    from Crypto.Signature import pkcs1_15, mldsa
    rsa = RSA.import_key(os.environ['TAKO_SERVER_RELEASE_SIGNING_KEY_PEM'])
    pq = MLDSA.import_key(os.environ['TAKO_RELEASE_MLDSA65_SIGNING_KEY_PEM'])
    if rsa.public_key() != RSA.import_key(verifier.RSA_PEM):
        raise ValueError('RSA signing key does not match the embedded release root')
    if pq.public_key() != MLDSA.import_key(verifier.MLDSA_PEM):
        raise ValueError('ML-DSA signing key does not match the embedded release root')
    manifests = sorted(directory.glob('*.sha256'))
    server = directory / 'tako-server-sha256s.txt'
    if server.exists():
        manifests.append(server)
    if not manifests:
        raise ValueError('no release checksums to sign')
    for path in manifests:
        data = verifier.read_bounded(path, 65536)
        rsa_sig = pkcs1_15.new(rsa).sign(SHA256.new(data))
        pq_sig = mldsa.new(pq).sign(data)
        # Verify exactly what will be published before writing either sidecar.
        verifier.verify(data, rsa_sig, pq_sig, data.decode('ascii').splitlines()[0].split('  ')[1])
        path.with_name(path.name + '.sig').write_bytes(rsa_sig)
        path.with_name(path.name + '.ml-dsa-65.sig').write_bytes(pq_sig)


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='tako-release-sign-') as directory:
        verifier.load_crypto(Path(directory))
        sign(Path(sys.argv[1]))
