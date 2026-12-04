//! Versioned, mandatory Ed25519 + ML-DSA-65 signatures for Tako identities.
//! SSH itself retains its separate standard OpenSSH key encoding.
use aws_lc_rs::signature::{ML_DSA_65, UnparsedPublicKey};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};

use crate::{Result, SigningPublicKey, SshPublicKey, error::invalid};

pub const MAX_SIGNATURE_BYTES: usize = 6 * 1024;
pub(crate) const VERSION: u32 = 0;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Signature {
    pub version: u32,
    pub ed25519: String,
    pub ml_dsa_65: String,
}

pub(crate) fn transcript(namespace: &str, message: &[u8]) -> Vec<u8> {
    let mut bytes = b"tako-hybrid-signature-v0\0".to_vec();
    bytes.extend_from_slice(&(namespace.len() as u64).to_be_bytes());
    bytes.extend_from_slice(namespace.as_bytes());
    bytes.extend_from_slice(&(message.len() as u64).to_be_bytes());
    bytes.extend_from_slice(message);
    bytes
}

pub fn verify(
    ssh: &SshPublicKey,
    pq: &SigningPublicKey,
    namespace: &str,
    message: &[u8],
    encoded: &str,
) -> Result<()> {
    if encoded.len() > MAX_SIGNATURE_BYTES {
        return Err(invalid("signature", "too large"));
    }
    let signature: Signature = serde_json::from_str(encoded)?;
    if signature.version != VERSION || serde_json::to_string(&signature)? != encoded {
        return Err(invalid(
            "signature",
            "unsupported or noncanonical signature",
        ));
    }
    let pq_signature = STANDARD
        .decode(&signature.ml_dsa_65)
        .map_err(|_| invalid("signature", "invalid encoding"))?;
    if pq_signature.len() != 3309 || STANDARD.encode(&pq_signature) != signature.ml_dsa_65 {
        return Err(invalid("signature", "invalid ML-DSA-65 signature"));
    }
    let classical = ssh_key::SshSig::from_pem(&signature.ed25519)?;
    if classical.hash_alg() != ssh_key::HashAlg::Sha256
        || classical.to_pem(ssh_key::LineEnding::LF)? != signature.ed25519
    {
        return Err(invalid("signature", "invalid Ed25519 signature"));
    }
    let transcript = transcript(namespace, message);
    ssh.parsed()?.verify(namespace, &transcript, &classical)?;
    UnparsedPublicKey::new(&ML_DSA_65, pq.as_bytes())
        .verify(&transcript, &pq_signature)
        .map_err(|_| invalid("signature", "ML-DSA-65 verification failed"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LocalDeviceKeys;

    #[test]
    fn both_signatures_are_required_and_bound_to_keys_message_and_namespace() {
        let keys = LocalDeviceKeys::generate().unwrap();
        let other = LocalDeviceKeys::generate().unwrap();
        let encoded = keys.sign("test", b"message").unwrap();
        let ssh = keys.ssh_public_key().unwrap();
        let pq = keys.signing_public_key().unwrap();
        verify(&ssh, &pq, "test", b"message", &encoded).unwrap();
        assert!(verify(&ssh, &pq, "other", b"message", &encoded).is_err());
        assert!(verify(&ssh, &pq, "test", b"changed", &encoded).is_err());
        assert!(
            verify(
                &other.ssh_public_key().unwrap(),
                &pq,
                "test",
                b"message",
                &encoded
            )
            .is_err()
        );
        assert!(
            verify(
                &ssh,
                &other.signing_public_key().unwrap(),
                "test",
                b"message",
                &encoded
            )
            .is_err()
        );
        for field in ["ed25519", "ml_dsa_65"] {
            let mut value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
            value.as_object_mut().unwrap().remove(field);
            assert!(verify(&ssh, &pq, "test", b"message", &value.to_string()).is_err());
            let mut signature: Signature = serde_json::from_str(&encoded).unwrap();
            let replacement: Signature =
                serde_json::from_str(&other.sign("test", b"message").unwrap()).unwrap();
            if field == "ed25519" {
                signature.ed25519 = replacement.ed25519;
            } else {
                signature.ml_dsa_65 = replacement.ml_dsa_65;
            }
            assert!(
                verify(
                    &ssh,
                    &pq,
                    "test",
                    b"message",
                    &serde_json::to_string(&signature).unwrap()
                )
                .is_err()
            );
        }
        let mut signature: Signature = serde_json::from_str(&encoded).unwrap();
        signature.version = u32::MAX;
        assert!(
            verify(
                &ssh,
                &pq,
                "test",
                b"message",
                &serde_json::to_string(&signature).unwrap()
            )
            .is_err()
        );
        assert!(verify(&ssh, &pq, "test", b"message", &(encoded.clone() + "\n")).is_err());
        assert!(
            verify(
                &ssh,
                &pq,
                "test",
                b"message",
                &"x".repeat(MAX_SIGNATURE_BYTES + 1)
            )
            .is_err()
        );
    }
}
