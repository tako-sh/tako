use aes_gcm::{
    Aes256Gcm, Nonce, Tag,
    aead::{AeadInOut, KeyInit, inout::InOutBuf},
};

use super::StateStoreError;

// State rows contain a 96-bit nonce, a detached GCM tag, and ciphertext.
// Write the payload directly into its final buffer in both directions.
const NONCE: usize = 12;
const HEADER: usize = NONCE + 16;

pub(super) fn encrypt_blob(key: &[u8; 32], plaintext: &[u8]) -> Result<Vec<u8>, StateStoreError> {
    let mut blob = vec![0; HEADER + plaintext.len()];
    let (header, ciphertext) = blob.split_at_mut(HEADER);
    let (nonce, tag) = header.split_at_mut(NONCE);
    getrandom::fill(nonce).map_err(|e| StateStoreError::Storage(format!("generate nonce: {e}")))?;
    let nonce = Nonce::try_from(&*nonce).expect("fixed nonce length");
    let payload = InOutBuf::new(plaintext, ciphertext).expect("equal payload lengths");
    let mac = Aes256Gcm::new(key.into())
        .encrypt_inout_detached(&nonce, &[], payload)
        .map_err(|e| StateStoreError::Storage(format!("encrypt: {e}")))?;
    tag.copy_from_slice(&mac);
    Ok(blob)
}

pub(super) fn decrypt_blob(key: &[u8; 32], blob: &[u8]) -> Result<Vec<u8>, StateStoreError> {
    let (header, ciphertext) = blob
        .split_at_checked(HEADER)
        .ok_or_else(|| StateStoreError::InvalidData("encrypted blob too short".into()))?;
    let (nonce, tag) = header.split_at(NONCE);
    let nonce = Nonce::try_from(nonce).expect("fixed nonce length");
    let tag = Tag::try_from(tag).expect("fixed tag length");
    let mut plaintext = vec![0; ciphertext.len()];
    let payload = InOutBuf::new(ciphertext, &mut plaintext).expect("equal payload lengths");
    Aes256Gcm::new(key.into())
        .decrypt_inout_detached(&nonce, &[], payload, &tag)
        .map_err(|e| StateStoreError::InvalidData(format!("decrypt secrets: {e}")))?;
    Ok(plaintext)
}

#[cfg(test)]
mod tests {
    use super::*;
    use openssl::symm::{Cipher, decrypt_aead, encrypt_aead};

    #[test]
    fn state_rows_interoperate_with_openssl_and_reject_tampering() {
        let key = [0x42; 32];
        for plaintext in [Vec::new(), b"stored secret".to_vec(), vec![0xff; 65537]] {
            let nonce = [0x19; 12];
            let mut tag = [0; 16];
            let encrypted = encrypt_aead(
                Cipher::aes_256_gcm(),
                &key,
                Some(&nonce),
                &[],
                &plaintext,
                &mut tag,
            )
            .unwrap();
            let openssl_row = [nonce.as_slice(), tag.as_slice(), &encrypted].concat();
            assert_eq!(decrypt_blob(&key, &openssl_row).unwrap(), plaintext);

            let blob = encrypt_blob(&key, &plaintext).unwrap();
            assert_eq!(
                decrypt_aead(
                    Cipher::aes_256_gcm(),
                    &key,
                    Some(&blob[..12]),
                    &[],
                    &blob[28..],
                    &blob[12..28]
                )
                .unwrap(),
                plaintext
            );
            assert!(decrypt_blob(&[0x43; 32], &blob).is_err());
            for index in [0, 12, blob.len() - 1] {
                let mut corrupt = blob.clone();
                corrupt[index] ^= 1;
                assert!(decrypt_blob(&key, &corrupt).is_err());
            }
        }
        for len in 0..28 {
            assert!(decrypt_blob(&key, &vec![0; len]).is_err());
        }
    }
}
