# Post-quantum migration status

This is an incomplete migration, not a claim that Tako is post-quantum safe everywhere.
Review date: 2026-12-04. Do not ship or describe the entire mesh as PQ protected until
the transport and trust-chain work below has been implemented and verified.

## Choices implemented in this branch

| Surface | Choice | Security boundary |
| --- | --- | --- |
| Native secret-key envelopes | HPKE X-Wing (X25519 + ML-KEM-768), HKDF-SHA256, AES-256-GCM | Fresh encapsulation per envelope; static recipients, no forward secrecy after recipient-key compromise |
| Native enrollment, RPCs, service leases, channel challenges, invocation proofs | Mandatory Ed25519 **and** ML-DSA-65 | Both sign the same versioned, namespace-bound transcript; all verifiers use the admitted key pair |
| Native management HTTPS | TLS 1.3, X25519MLKEM768, ML-DSA-65 CA/leaf and handshake signatures, AES-256-GCM or ChaCha20-Poly1305 | Only the pinned CA; no classical KEX/signature fallback, TLS 1.2, resumption or early data |
| Bootstrap/admin SSH and native interactive SSH | `mlkem768x25519-sha256` only | PQ session confidentiality; host/user authentication remains classical |
| Secret values and backups at rest | Retain AES-256-GCM | 256-bit symmetric encryption is appropriate; changing it adds migration risk without fixing public-key exposure |

These choices reuse HPKE, AWS-LC, Rustls, OpenSSL, and OpenSSH/russh implementations.
There is no bespoke KEM combiner or modified WireGuard handshake in this change.
ML-KEM-768 / ML-DSA-65 offer a practical middle parameter set; 1024/87 is not needed
for this threat model. The existing passphrase PBKDF2-HMAC-SHA256 derivation is not
relabelled as PQ protection: passphrase entropy remains its limiting factor. A
memory-hard Argon2id migration needs an explicit new key/salt format and should not
silently change the key derived from an existing environment key ID.

HPKE's X-Wing integration follows a CFRG draft. The pinned Rust HPKE project does
not claim a current paid security audit; review of an older version does not cover
this integration. Obtain cryptographic review of the composed protocol, parser
bounds, persistence, and lifecycle before promoting the migration for production.

## Work required for complete mesh coverage

1. **WireGuard:** current Linux kernel WireGuard and BoringTun handshakes remain
   classical. This includes server-to-server traffic, `tako connect`, and the
   embedded `tako ssh` tunnel. Adopt an existing PQ transport implementation across
   all three paths. The preferred confidentiality direction is Tailscale's hybrid
   wireguard-go engine, pinned to a reviewed revision with hybrid negotiation
   mandatory per admitted peer. This needs a shared packaging/runtime integration;
   the Linux kernel interface cannot consume its changed handshake. Its classical
   static authentication also does not solve active quantum impersonation.
   Rosenpass is the alternative when retaining standard WireGuard and obtaining PQ
   peer authentication: it supplies freshly negotiated PSKs, but adds daemon,
   key-distribution, rekey synchronization and large-public-key requirements.
   Do not substitute a static network-wide PSK or invent a new handshake.
   Acceptance requires Linux/macOS interop, classical-peer rejection, restart and
   rekey failure closure, revocation, packet loss, and an actual encrypted data
   exchange on every path, including the rootless SSH tunnel.
2. **Corrosion:** its pinned external binary has its own TLS stack and independent
   ECDSA certificates. Verify or upgrade its hybrid KEX and ML-DSA support before
   changing its certificates. Changing the CLI's Rustls provider cannot change
   this binary. Registry confidentiality/authenticity must hold against active
   quantum attackers too; only changing secret envelopes is insufficient.
3. **Release trust:** require an ML-DSA signature alongside the existing RSA
   signature, across publication, installation and upgrades. Provision a protected
   CI signing key and independently review the public trust anchor. Never generate
   an unauthenticated replacement root in an installer or silently accept only one
   signature. The existing RSA verification is unchanged in this branch.
4. **External TLS and SSH authentication:** public ACME/Web PKI, package registries,
   object stores, database services, provider APIs, SSH host/user keys, and operator
   bootstrap channels have their own capabilities and roots. Audit negotiation
   and retention requirements with each provider. Do not force private ML-DSA
   certificates onto public browser ingress or promise PQ protection for a peer
   whose stack cannot provide it.

## Coordinated upgrade

Protocol v0 permits this breaking change. Enrollment and local key files move to
version 3, device IDs bind all four public keys, and key envelopes move to version
2. Exported CI identities use `tako-identity-v2-` with bounded Zstandard-compressed
JSON so repeated PQ enrollment records and certificate pins fit within a 48 KiB
secret. They retain the complete validation material; compression is not encryption.
There is no automatic downgrade or in-place identity conversion. Upgrade all
producers and consumers together and freshly enroll devices/servers. Preserve old
state and keys needed for recovery; recover old secrets with the old version and
republish them into the new network. Preserve backup data keys needed by retained
backups. Never delete old keys merely because the new version refuses their file
format. A protocol bypass flag is not a cryptographic migration.

SSH endpoints must support ML-KEM before bootstrap; interactive workstations also
need OpenSSH 9.9+. Public TLS stays independently configurable. The management
policy intentionally fails on old HTTPS endpoints. No change protects ciphertext
that an attacker recorded before the migration; rotate long-lived external
credentials where exposure of historical ciphertext would remain consequential.

## Primary references

- [Tailscale's hybrid key-exchange release](https://tailscale.com/blog/pqc-key-exchange)
  and [its WireGuard engine](https://github.com/tailscale/wireguard-go).
- [NIST ML-KEM, FIPS 203](https://csrc.nist.gov/pubs/fips/203/final) and
  [ML-DSA, FIPS 204](https://csrc.nist.gov/pubs/fips/204/final).
- [HPKE, RFC 9180](https://www.rfc-editor.org/rfc/rfc9180.html),
  [X-Wing specification](https://datatracker.ietf.org/doc/draft-connolly-cfrg-xwing/),
  and [Rust HPKE implementation and audit status](https://github.com/rozbb/rust-hpke).
- [OpenSSH 9.9 release notes](https://www.openssh.com/txt/release-9.9).
- [Rosenpass architecture and rekeying](https://rosenpass.eu/about/).

RSA and ECC remain useful against known classical attacks at appropriate key
sizes. The migration addresses future quantum attacks and collection of traffic
today for later decryption; a PQ release is not evidence that classical public-key
cryptography has already been broken in practice.
