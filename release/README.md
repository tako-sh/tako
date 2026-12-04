# Release signing roots

`rsa.pem` is the existing RSA-3072 root. `ml-dsa-65.pem` is an independent
ML-DSA-65 root. Both signatures are mandatory. These files are public keys;
private keys must never be committed.

The protected GitHub `release` environment supplies
`TAKO_SERVER_RELEASE_SIGNING_KEY_PEM` and
`TAKO_RELEASE_MLDSA65_SIGNING_KEY_PEM`. Provision the latter with the independent
PKCS#8 PEM private key matching `ml-dsa-65.pem`. The publisher checks both public
keys before signing any asset and fails if either key is absent or mismatched.

Run `python3 scripts/build-server-installer.py` after changing the verifier.
`python3 -m unittest discover -s scripts/tests -v` checks installer embedding and
signature enforcement. The Rust verifier tests the same PyCryptodome-generated
fixtures, using OpenSSL. `test-fixtures/` contains independent public test roots
and signatures, never production private material.
