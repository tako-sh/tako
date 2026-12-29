//! Release authenticity is the conjunction of independent RSA and ML-DSA roots.
use openssl::{hash::MessageDigest, pkey::PKey, sign::Verifier};

const RSA: &[u8] = include_bytes!("rsa.pem");
const MLDSA: &[u8] = include_bytes!("ml-dsa-65.pem");

pub(crate) fn verify(manifest: &[u8], rsa: &[u8], pq: &[u8]) -> Result<(), String> {
    verify_with_keys(manifest, rsa, pq, RSA, MLDSA)
        .map_err(|_| "release signature verification failed".to_owned())
}

fn verify_with_keys(
    manifest: &[u8],
    rsa: &[u8],
    pq: &[u8],
    rsa_key: &[u8],
    pq_key: &[u8],
) -> Result<(), ()> {
    if manifest.len() > 65536 || rsa.len() != 384 || pq.len() != 3309 {
        return Err(());
    }
    let rsa_key = PKey::public_key_from_pem(rsa_key).map_err(|_| ())?;
    let pq_key = PKey::public_key_from_pem(pq_key).map_err(|_| ())?;
    let mut classical = Verifier::new(MessageDigest::sha256(), &rsa_key).map_err(|_| ())?;
    let mut quantum = Verifier::new_without_digest(&pq_key).map_err(|_| ())?;
    if !classical.verify_oneshot(rsa, manifest).map_err(|_| ())?
        || !quantum.verify_oneshot(pq, manifest).map_err(|_| ())?
    {
        return Err(());
    }
    Ok(())
}

pub(crate) fn checksum(manifest: &[u8], filename: &str) -> Result<String, String> {
    let text = std::str::from_utf8(manifest).map_err(|_| "invalid release manifest")?;
    let mut entries = std::collections::BTreeMap::new();
    for line in text.lines() {
        let (hash, name) = line.split_once("  ").ok_or("invalid release manifest")?;
        if hash.len() != 64
            || !hash
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            || name.is_empty()
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
            || entries.insert(name, hash).is_some()
        {
            return Err("invalid or duplicate release checksum entry".into());
        }
    }
    entries
        .get(filename)
        .map(|s| (*s).to_owned())
        .ok_or_else(|| format!("checksum manifest missing entry for '{filename}'"))
}

#[cfg(test)]
mod tests {
    use super::*;
    const MANIFEST: &[u8] = include_bytes!("test-fixtures/checksum");
    const RSA_SIG: &[u8] = include_bytes!("test-fixtures/checksum.sig");
    const PQ_SIG: &[u8] = include_bytes!("test-fixtures/checksum.ml-dsa-65.sig");
    const RSA_KEY: &[u8] = include_bytes!("test-fixtures/rsa.pem");
    const PQ_KEY: &[u8] = include_bytes!("test-fixtures/ml-dsa-65.pem");
    #[test]
    fn openssl_verifies_pycryptodome_signatures_and_requires_both() {
        let verify = |m, r, p| verify_with_keys(m, r, p, RSA_KEY, PQ_KEY);
        verify(MANIFEST, RSA_SIG, PQ_SIG).unwrap();
        assert!(verify(MANIFEST, RSA_SIG, &[]).is_err());
        assert!(verify(MANIFEST, &[], PQ_SIG).is_err());
        let mut corrupt = PQ_SIG.to_vec();
        corrupt[0] ^= 1;
        assert!(verify(MANIFEST, RSA_SIG, &corrupt).is_err());
        let mut corrupt = RSA_SIG.to_vec();
        corrupt[0] ^= 1;
        assert!(verify(MANIFEST, &corrupt, PQ_SIG).is_err());
        assert!(verify(b"modified", RSA_SIG, PQ_SIG).is_err());
        assert!(super::verify(MANIFEST, RSA_SIG, PQ_SIG).is_err());
        assert_eq!(
            checksum(MANIFEST, "fixture.tar.gz").unwrap(),
            "1".repeat(64)
        );
        assert!(checksum(MANIFEST, "other.tar.gz").is_err());
        assert!(checksum(&[MANIFEST, MANIFEST].concat(), "fixture.tar.gz").is_err());
    }
}
