# Post-quantum cryptography

Tako's native network uses post-quantum key exchange and authentication for its
control plane, WireGuard key distribution, and encrypted secret envelopes.
Its release verifier requires both classical and post-quantum signatures.

## Cryptographic choices

| Surface                                                          | Algorithms and enforcement                                                                                                                            |
| ---------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------- |
| Private management HTTPS                                         | TLS 1.3 with X25519MLKEM768, pinned ML-DSA-65 CA and leaf, AES-256-GCM or ChaCha20-Poly1305; no classical exchange, TLS 1.2, resumption or early data |
| Enrollment, RPCs, service leases, channels and invocation proofs | Both Ed25519 and ML-DSA-65 signatures over the same namespace-bound transcript                                                                        |
| Secret-key envelopes                                             | HPKE X-Wing (X25519 + ML-KEM-768), HKDF-SHA256 and AES-256-GCM, bound to the recipient and operation                                                  |
| Server mesh, `tako connect`, rootless `tako ssh`                 | Standard WireGuard with independent random 256-bit preshared keys delivered through the authenticated PQ control channel                              |
| Server state replication                                         | Current server membership and dual-signed requests over pinned hybrid TLS                                                                             |
| Release archives                                                 | Both RSA-3072/SHA-256 and independent ML-DSA-65 signatures over named SHA-256 checksums, verified before extraction                                   |
| Secret values and backups at rest                                | AES-256-GCM                                                                                                                                           |
| SSH session key exchange                                         | `mlkem768x25519-sha256`; native SSH additionally runs inside the keyed WireGuard transport                                                            |

ML-KEM-768 and ML-DSA-65 provide a practical middle parameter set. The implementation
uses AWS-LC, Rustls, OpenSSL, HPKE, OpenSSH/russh, and standard WireGuard. It does not
modify WireGuard's handshake or implement its own KEM combiner.

## WireGuard key lifecycle

Each peer pair receives a different random key. A signed request goes over a fresh,
pinned hybrid TLS connection to the server's HTTPS endpoint. The response is also
HPKE sealed to the recipient and binds the network, both peers, generation, and
expiry. Client requests require full membership and both device signatures. For a
server pair, the lower device ID initiates, avoiding competing rotations.

Keys renew after 60 seconds and expire after at most 180 seconds, bounded by
membership expiry. Peers recheck their current generation every 10 seconds so a
restarted responder can restore its lost key before the next rotation. A missing,
zero, expired or revoked key never installs an unkeyed peer. A new generation or
recovered key removes the previous WireGuard session before installing its
replacement. Repeated requests for the same generation do not
extend its lifetime. Restart requires a fresh exchange; key material is not
persisted in host state, recovery files, or WireGuard configuration files.

Renewal uses public HTTPS and does not depend on an existing tunnel. Bounded
background workers keep it out of the server authority loop. Clients remove
expired peers; the rootless SSH tunnel closes on expiry. The server's nftables
sets enforce expiry in both directions, before established-flow exceptions, even
if the agent or helper stops.

WireGuard's PSK mixing provides the additional post-quantum symmetric protection.
The distribution channel authenticates both endpoints with PQ signatures and uses
fresh hybrid key exchange; it is not a static network-wide PSK. The protocol
composition and lifecycle still merit independent security review.

## Release trust

The CLI and standalone installers embed the same two public roots. Every official
archive has a checksum file and both signature sidecars. The release workflow
checks that both protected signing keys match the embedded roots before publishing.
Missing or invalid signatures fail closed. The server archive also contains its
installer, so a verified server update cannot execute a separately fetched script.

The Rust verifier uses vendored OpenSSL. The standalone server installer verifies
both signatures with the host's OpenSSL 3.5+ before extraction. The CLI installer
uses a SHA-256-pinned
PyCryptodome 4.2.0 wheel in an isolated temporary directory, supporting CPython 3.9+
on Linux x86_64/aarch64 and macOS. No verifier code runs before the dependency hash
is checked. Explicit local `file://` builds remain an administrator trust decision.

## Trust boundaries

Initial installation, first server bootstrap, public browser HTTPS, public dev
tunnels, Homebrew, provider APIs, registries, databases and object stores have
external peers or trust roots. Their security depends on those systems; native
network protection does not change their negotiated algorithms. SSH host/user keys
remain classical; native SSH gains PQ authentication from its outer keyed tunnel,
while first bootstrap requires a trusted operator channel.

Secret envelopes do not have forward secrecy after compromise of the recipient's
private decryption key. Passphrase-derived keys depend on passphrase entropy.
Previously collected classical ciphertext is unchanged. RSA and ECC have not been
broken by known practical classical attacks; this work addresses future quantum
attacks, including collection of encrypted traffic today for later decryption.

## References

- [WireGuard protocol and post-quantum PSK mixing](https://www.wireguard.com/protocol/).
- [Tailscale hybrid key exchange](https://tailscale.com/blog/pqc-key-exchange).
- [NIST ML-KEM, FIPS 203](https://csrc.nist.gov/pubs/fips/203/final) and
  [ML-DSA, FIPS 204](https://csrc.nist.gov/pubs/fips/204/final).
- [HPKE, RFC 9180](https://www.rfc-editor.org/rfc/rfc9180.html) and
  [X-Wing](https://datatracker.ietf.org/doc/draft-connolly-cfrg-xwing/).
- [OpenSSH 9.9](https://www.openssh.com/txt/release-9.9).
- [PyCryptodome ML-DSA](https://www.pycryptodome.org/src/signature/mldsa) and
  [implementation changelog](https://www.pycryptodome.org/src/changelog).
