# Release signing roots

`rsa.pem` is the existing RSA-3072 root. `ml-dsa-65.pem` is an independent
ML-DSA-65 root. Both signatures are mandatory. These files are public keys;
private keys must never be committed.

The protected GitHub `release` environment supplies
`TAKO_SERVER_RELEASE_SIGNING_KEY_PEM` and
`TAKO_RELEASE_MLDSA65_SIGNING_KEY_PEM`. Provision the latter with the independent
PKCS#8 PEM private key matching `ml-dsa-65.pem`. The publisher checks both public
keys before signing any asset and fails if either key is absent or mismatched.

Run `sh scripts/build-server-installer.sh` after changing the verifier.
`bun test scripts/tests` checks installer embedding and signature enforcement.
Both installed installers verify releases with OpenSSL 3.5+ before extraction;
the Rust verifier checks the same fixture signatures with its OpenSSL dependency.
`test-fixtures/` contains independent public test roots and signatures, never
production private material.
