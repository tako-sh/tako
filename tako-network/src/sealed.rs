//! HPKE X-Wing / HKDF-SHA256 / AES-256-GCM key envelopes.
//! Independently generated recipient keys; content encryption remains AES-256-GCM.
use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use hpke::{
    Deserializable, Kem, OpModeR, OpModeS, Serializable, aead::AesGcm256, kdf::HkdfSha256,
    kem::XWing,
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{EncryptionPublicKey, LocalDeviceKeys, Result, error::invalid};

pub const MAX_SECRET_BYTES: usize = 32 * 1024;
const DOMAIN: &[u8] = b"tako-network-secret-envelope-v2\0";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ciphertext {
    pub nonce: String,
    pub value: String,
    pub tag: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SealedValue {
    pub version: u32,
    pub encapsulated_key: String,
    pub ciphertext: String,
}

fn decode(value: &str, max: usize) -> Result<Vec<u8>> {
    if value.len() > max.div_ceil(3) * 4 {
        return Err(invalid("encrypted value", "too large"));
    }
    let bytes = STANDARD
        .decode(value)
        .map_err(|_| invalid("encrypted value", "invalid base64"))?;
    if bytes.len() > max || STANDARD.encode(&bytes) != value {
        return Err(invalid("encrypted value", "noncanonical encoding"));
    }
    Ok(bytes)
}

pub fn random_content_key() -> Result<Zeroizing<[u8; 32]>> {
    let mut key = Zeroizing::new([0; 32]);
    getrandom::fill(key.as_mut()).map_err(|_| invalid("randomness", "OS entropy unavailable"))?;
    Ok(key)
}

impl Ciphertext {
    pub fn encrypt(key: &[u8; 32], plaintext: &[u8], context: &[u8]) -> Result<Self> {
        if plaintext.len() > MAX_SECRET_BYTES || context.len() > 4096 {
            return Err(invalid("encrypted value", "too large"));
        }
        let mut nonce = [0; 12];
        getrandom::fill(&mut nonce).map_err(|_| invalid("randomness", "OS entropy unavailable"))?;
        let encrypted = Aes256Gcm::new(key.into())
            .encrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: plaintext,
                    aad: context,
                },
            )
            .map_err(|_| invalid("encrypted value", "encryption failed"))?;
        // The wire envelope stores the tag separately; RustCrypto appends it.
        let (value, tag) = encrypted.split_at(encrypted.len() - 16);
        Ok(Self {
            nonce: STANDARD.encode(nonce),
            value: STANDARD.encode(value),
            tag: STANDARD.encode(tag),
        })
    }

    pub fn validate(&self) -> Result<()> {
        if decode(&self.nonce, 12)?.len() != 12 || decode(&self.tag, 16)?.len() != 16 {
            return Err(invalid("encrypted value", "invalid nonce or tag"));
        }
        decode(&self.value, MAX_SECRET_BYTES)?;
        Ok(())
    }

    pub fn decrypt(&self, key: &[u8; 32], context: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
        self.validate()?;
        if context.len() > 4096 {
            return Err(invalid("encrypted value", "context too large"));
        }
        let nonce = Nonce::try_from(decode(&self.nonce, 12)?.as_slice())
            .map_err(|_| invalid("encrypted value", "invalid nonce"))?;
        let mut encrypted = decode(&self.value, MAX_SECRET_BYTES)?;
        encrypted.extend_from_slice(&decode(&self.tag, 16)?);
        Aes256Gcm::new(key.into())
            .decrypt(
                &nonce,
                Payload {
                    msg: &encrypted,
                    aad: context,
                },
            )
            .map(Zeroizing::new)
            .map_err(|_| invalid("encrypted value", "authentication failed"))
    }
}

impl SealedValue {
    pub fn validate(&self) -> Result<()> {
        if self.version != 2 || decode(&self.encapsulated_key, 1120)?.len() != 1120 {
            return Err(invalid(
                "secret envelope",
                "unsupported suite or invalid encapsulation",
            ));
        }
        let ciphertext = decode(&self.ciphertext, MAX_SECRET_BYTES + 16)?;
        if ciphertext.len() < 16 {
            return Err(invalid("secret envelope", "missing authentication tag"));
        }
        Ok(())
    }

    pub fn seal(recipient: &EncryptionPublicKey, plaintext: &[u8], context: &[u8]) -> Result<Self> {
        if plaintext.len() > MAX_SECRET_BYTES || context.len() > 4096 {
            return Err(invalid("secret envelope", "too large"));
        }
        let public = <XWing as Kem>::PublicKey::from_bytes(recipient.as_bytes())
            .map_err(|_| invalid("secret envelope", "invalid recipient"))?;
        let (encapsulated, ciphertext) = hpke::single_shot_seal::<AesGcm256, HkdfSha256, XWing>(
            &OpModeS::Base,
            &public,
            DOMAIN,
            plaintext,
            context,
        )
        .map_err(|_| invalid("secret envelope", "encryption failed"))?;
        Ok(Self {
            version: 2,
            encapsulated_key: STANDARD.encode(encapsulated.to_bytes()),
            ciphertext: STANDARD.encode(ciphertext),
        })
    }

    pub fn open(&self, keys: &LocalDeviceKeys, context: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
        self.validate()?;
        if context.len() > 4096 {
            return Err(invalid("secret envelope", "context too large"));
        }
        let encapsulated =
            <XWing as Kem>::EncappedKey::from_bytes(&decode(&self.encapsulated_key, 1120)?)
                .map_err(|_| invalid("secret envelope", "invalid encapsulation"))?;
        hpke::single_shot_open::<AesGcm256, HkdfSha256, XWing>(
            &OpModeR::Base,
            &keys.encryption,
            &encapsulated,
            DOMAIN,
            &decode(&self.ciphertext, MAX_SECRET_BYTES + 16)?,
            context,
        )
        .map(Zeroizing::new)
        .map_err(|_| invalid("secret envelope", "authentication failed"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_ciphertext_still_interoperates_with_openssl() {
        use openssl::symm::{Cipher, decrypt_aead, encrypt_aead};
        let key = random_content_key().unwrap();
        let context = b"network/app/production/API_KEY/revision";
        for plaintext in [Vec::new(), b"secret".to_vec(), vec![0x83; MAX_SECRET_BYTES]] {
            let encrypted = Ciphertext::encrypt(&key, &plaintext, context).unwrap();
            let nonce = STANDARD.decode(&encrypted.nonce).unwrap();
            let value = STANDARD.decode(&encrypted.value).unwrap();
            let tag = STANDARD.decode(&encrypted.tag).unwrap();
            assert_eq!(
                decrypt_aead(
                    Cipher::aes_256_gcm(),
                    key.as_slice(),
                    Some(&nonce),
                    context,
                    &value,
                    &tag
                )
                .unwrap(),
                plaintext
            );
            let mut tag = [0; 16];
            let value = encrypt_aead(
                Cipher::aes_256_gcm(),
                key.as_slice(),
                Some(&nonce),
                context,
                &plaintext,
                &mut tag,
            )
            .unwrap();
            let compatible = Ciphertext {
                nonce: STANDARD.encode(nonce),
                value: STANDARD.encode(value),
                tag: STANDARD.encode(tag),
            };
            assert_eq!(*compatible.decrypt(&key, context).unwrap(), plaintext);
        }
    }

    #[test]
    fn envelope_binds_recipient_context_and_every_ciphertext_component() {
        let keys = LocalDeviceKeys::generate().unwrap();
        let other = LocalDeviceKeys::generate().unwrap();
        let context = b"network/app/production/API_KEY/revision";
        let sealed = SealedValue::seal(
            &keys.encryption_public_key().unwrap(),
            b"private value",
            context,
        )
        .unwrap();
        assert_eq!(&*sealed.open(&keys, context).unwrap(), b"private value");
        assert!(sealed.open(&other, context).is_err());
        assert!(
            sealed
                .open(&keys, b"network/app/staging/API_KEY/revision")
                .is_err()
        );
        for component in 0..4 {
            let mut corrupt = sealed.clone();
            match component {
                0 => corrupt.encapsulated_key = STANDARD.encode([1; 1120]),
                1 => corrupt.version = 1,
                2 => corrupt.ciphertext = STANDARD.encode([1; 16]),
                _ => corrupt.ciphertext = STANDARD.encode(b"corrupt value"),
            }
            assert!(corrupt.open(&keys, context).is_err());
        }
    }

    #[test]
    fn envelopes_are_randomized_bounded_and_survive_key_persistence() {
        let keys = LocalDeviceKeys::generate().unwrap();
        let public = keys.encryption_public_key().unwrap();
        assert_ne!(public.as_bytes(), keys.wg_public_key().unwrap().as_bytes());
        let first = SealedValue::seal(&public, b"value", b"context").unwrap();
        let second = SealedValue::seal(&public, b"value", b"context").unwrap();
        assert_ne!(first, second);
        let directory = crate::private_tempdir();
        let path = directory.path().join("identity.json");
        keys.save_new(&path).unwrap();
        let loaded = LocalDeviceKeys::load(&path).unwrap();
        assert_eq!(loaded.encryption_public_key().unwrap(), public);
        assert_eq!(&*first.open(&loaded, b"context").unwrap(), b"value");
        assert!(SealedValue::seal(&public, &vec![0; MAX_SECRET_BYTES + 1], b"context").is_err());
        let mut corrupt = first;
        corrupt.encapsulated_key.push('\n');
        assert!(corrupt.open(&loaded, b"context").is_err());
    }
}
