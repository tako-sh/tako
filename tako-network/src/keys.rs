use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, PqdsaKeyPair};
use hpke::{Deserializable, Kem, Serializable, kem::XWing};
use std::path::Path;

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use ssh_key::{getrandom::SysRng, rand_core::UnwrapErr};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroizing;

use crate::{
    DeviceId, DeviceKind, DeviceName, ENROLLMENT_NAMESPACE, ENROLLMENT_VERSION,
    EncryptionPublicKey, EnrollmentRequest, NetworkId, RequestId, Result, SshPublicKey,
    WgPublicKey, error::invalid,
};

pub struct LocalDeviceKeys {
    pub(crate) wg: StaticSecret,
    pub(crate) encryption: <XWing as Kem>::PrivateKey,
    signing: PqdsaKeyPair,
    ssh: ssh_key::PrivateKey,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SecretFile {
    version: u32,
    ssh_private_key: Zeroizing<String>,
    wg_private_key: Zeroizing<String>,
    encryption_private_key: Zeroizing<String>,
    signing_private_key: Zeroizing<String>,
}

impl LocalDeviceKeys {
    pub fn generate() -> Result<Self> {
        Ok(Self {
            wg: new_x25519_secret()?,
            encryption: XWing::gen_keypair().0,
            signing: PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)
                .map_err(|_| invalid("signing key", "ML-DSA key generation failed"))?,
            ssh: ssh_key::PrivateKey::random(&mut UnwrapErr(SysRng), ssh_key::Algorithm::Ed25519)?,
        })
    }

    pub fn wg_public_key(&self) -> Result<WgPublicKey> {
        WgPublicKey::from_bytes(PublicKey::from(&self.wg).to_bytes())
    }

    pub fn ssh_public_key(&self) -> Result<SshPublicKey> {
        let mut public = self.ssh.public_key().clone();
        public.set_comment("");
        public.to_openssh()?.parse()
    }

    pub fn encryption_public_key(&self) -> Result<EncryptionPublicKey> {
        EncryptionPublicKey::from_bytes(&XWing::sk_to_pk(&self.encryption).to_bytes())
    }

    pub fn signing_public_key(&self) -> Result<crate::SigningPublicKey> {
        crate::SigningPublicKey::from_bytes(self.signing.public_key().as_ref())
    }

    pub fn device_id(&self, network: &NetworkId, kind: DeviceKind) -> Result<DeviceId> {
        DeviceId::from_keys(
            network,
            kind,
            &self.ssh_public_key()?,
            &self.wg_public_key()?,
            &self.signing_public_key()?,
            &self.encryption_public_key()?,
        )
    }

    /// Export only to the privileged WireGuard configurator, never a public profile.
    pub fn wireguard_private_key(&self) -> Result<Zeroizing<String>> {
        Ok(Zeroizing::new(STANDARD.encode(self.wg.as_bytes())))
    }

    /// Export only to a temporary owner-only identity file for the SSH client.
    /// Pass its path to SSH, never the key contents as an argument or log value.
    pub fn ssh_private_key(&self) -> Result<Zeroizing<String>> {
        Ok(self.ssh.to_openssh(ssh_key::LineEnding::LF)?)
    }

    pub fn sign(&self, namespace: &str, message: &[u8]) -> Result<String> {
        let transcript = crate::signature::transcript(namespace, message);
        let mut pq = vec![0u8; 3309];
        let len = self
            .signing
            .sign(&transcript, &mut pq)
            .map_err(|_| invalid("signature", "ML-DSA signing failed"))?;
        if len != pq.len() {
            return Err(invalid("signature", "unexpected ML-DSA signature size"));
        }
        Ok(serde_json::to_string(&crate::signature::Signature {
            version: crate::signature::VERSION,
            ed25519: self
                .ssh
                .sign(namespace, ssh_key::HashAlg::Sha256, &transcript)?
                .to_pem(ssh_key::LineEnding::LF)?,
            ml_dsa_65: STANDARD.encode(pq),
        })?)
    }

    pub fn enrollment_request(
        &self,
        network_id: Option<NetworkId>,
        kind: DeviceKind,
        name: DeviceName,
    ) -> Result<EnrollmentRequest> {
        self.enrollment_request_expiring(network_id, kind, name, None)
    }

    pub fn enrollment_request_expiring(
        &self,
        network_id: Option<NetworkId>,
        kind: DeviceKind,
        name: DeviceName,
        expires_at: Option<u64>,
    ) -> Result<EnrollmentRequest> {
        let mut request = EnrollmentRequest {
            version: ENROLLMENT_VERSION,
            device_id: network_id
                .as_ref()
                .map(|network| self.device_id(network, kind))
                .transpose()?,
            network_id,
            kind,
            request_id: RequestId::random()?,
            name,
            wg_public_key: self.wg_public_key()?,
            ssh_public_key: self.ssh_public_key()?,
            encryption_public_key: self.encryption_public_key()?,
            signing_public_key: self.signing_public_key()?,
            expires_at,
            proof: String::new(),
        };
        request.proof = self.sign(ENROLLMENT_NAMESPACE, &request.canonical_bytes()?)?;
        Ok(request)
    }

    /// Atomically publishes a new 0600 key file without replacing any existing path.
    pub fn save_new(&self, path: &Path) -> Result<()> {
        secure_file::save_new(path, &self.to_private_bytes()?)
    }

    /// Private IPC handoff to the local tunnel helper. Never publish or log.
    pub fn to_private_bytes(&self) -> Result<Zeroizing<Vec<u8>>> {
        let payload = SecretFile {
            version: 0,
            ssh_private_key: self.ssh_private_key()?,
            wg_private_key: self.wireguard_private_key()?,
            signing_private_key: Zeroizing::new(
                STANDARD.encode(
                    self.signing
                        .to_pkcs8v1()
                        .map_err(|_| invalid("signing key", "serialization failed"))?
                        .as_ref(),
                ),
            ),
            encryption_private_key: Zeroizing::new(
                STANDARD.encode(Zeroizing::new(self.encryption.to_bytes()).as_slice()),
            ),
        };
        Ok(Zeroizing::new(serde_json::to_vec(&payload)?))
    }

    pub fn load(path: &Path) -> Result<Self> {
        let bytes = secure_file::load(path)?;
        Self::from_private_bytes(&bytes)
    }

    /// Decode a bounded private handoff after the caller authenticates its IPC.
    pub fn from_private_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > 32 * 1024 {
            return Err(invalid("key file", "too large"));
        }
        let payload: SecretFile =
            serde_json::from_slice(bytes).map_err(|_| invalid("key file", "invalid encoding"))?;
        if payload.version != 0 {
            return Err(invalid("key file", "unsupported version"));
        }
        let ssh = ssh_key::PrivateKey::from_openssh(payload.ssh_private_key.as_bytes())?;
        if ssh.algorithm() != ssh_key::Algorithm::Ed25519 || ssh.is_encrypted() {
            return Err(invalid(
                "SSH private key",
                "expected unencrypted Ed25519 key",
            ));
        }
        let raw = Zeroizing::new(
            STANDARD
                .decode(payload.wg_private_key.as_bytes())
                .map_err(|_| invalid("WG private key", "invalid base64"))?,
        );
        if raw.len() != 32
            || STANDARD.encode(raw.as_slice()) != *payload.wg_private_key
            || raw.iter().all(|b| *b == 0)
        {
            return Err(invalid("WG private key", "invalid 32-byte key"));
        }
        let encryption_raw = Zeroizing::new(
            STANDARD
                .decode(payload.encryption_private_key.as_bytes())
                .map_err(|_| invalid("encryption private key", "invalid base64"))?,
        );
        if encryption_raw.len() != 32
            || STANDARD.encode(encryption_raw.as_slice()) != *payload.encryption_private_key
            || encryption_raw.iter().all(|b| *b == 0)
            || encryption_raw.as_slice() == raw.as_slice()
        {
            return Err(invalid(
                "encryption private key",
                "expected a separate 32-byte key",
            ));
        }
        let signing_raw = Zeroizing::new(
            STANDARD
                .decode(payload.signing_private_key.as_bytes())
                .map_err(|_| invalid("signing key", "invalid base64"))?,
        );
        if STANDARD.encode(signing_raw.as_slice()) != *payload.signing_private_key {
            return Err(invalid("signing key", "noncanonical encoding"));
        }
        let keys = Self {
            ssh,
            wg: StaticSecret::from(
                <[u8; 32]>::try_from(raw.as_slice()).expect("validated key length"),
            ),
            encryption: <XWing as Kem>::PrivateKey::from_bytes(&encryption_raw)
                .map_err(|_| invalid("encryption key", "invalid X-Wing seed"))?,
            signing: PqdsaKeyPair::from_pkcs8(&ML_DSA_65_SIGNING, &signing_raw)
                .map_err(|_| invalid("signing key", "invalid ML-DSA private key"))?,
        };
        keys.wg_public_key()?;
        keys.ssh_public_key()?;
        keys.encryption_public_key()?;
        keys.signing_public_key()?;
        Ok(keys)
    }
}

pub(crate) fn new_x25519_secret() -> Result<StaticSecret> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    getrandom::fill(bytes.as_mut()).map_err(|_| invalid("randomness", "OS entropy unavailable"))?;
    // Persist the same clamped scalar representation as OpenSSL and WireGuard.
    bytes[0] &= 248;
    bytes[31] &= 127;
    bytes[31] |= 64;
    Ok(StaticSecret::from(*bytes))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use openssl::pkey::PKey;

    #[test]
    fn openssl_wireguard_key_keeps_its_identity_in_the_pq_key_file() {
        let wg = PKey::generate_x25519().unwrap();
        let mut keys = LocalDeviceKeys::generate().unwrap();
        keys.wg = StaticSecret::from(<[u8; 32]>::try_from(wg.raw_private_key().unwrap()).unwrap());
        let dir = crate::private_tempdir();
        let original = dir.path().join("openssl.json");
        keys.save_new(&original).unwrap();
        let payload: SecretFile =
            serde_json::from_slice(&secure_file::load(&original).unwrap()).unwrap();
        let loaded = LocalDeviceKeys::load(&original).unwrap();
        assert_eq!(
            loaded.wg_public_key().unwrap().as_bytes().as_slice(),
            wg.raw_public_key().unwrap()
        );
        assert_eq!(
            loaded.encryption_public_key().unwrap(),
            keys.encryption_public_key().unwrap()
        );
        assert_eq!(
            loaded.signing_public_key().unwrap(),
            keys.signing_public_key().unwrap()
        );
        assert_eq!(
            loaded.wireguard_private_key().unwrap(),
            payload.wg_private_key
        );
        let saved = dir.path().join("rustcrypto.json");
        loaded.save_new(&saved).unwrap();
        let saved: SecretFile =
            serde_json::from_slice(&secure_file::load(&saved).unwrap()).unwrap();
        assert_eq!(saved.wg_private_key, payload.wg_private_key);
        assert_eq!(saved.encryption_private_key, payload.encryption_private_key);
        assert_eq!(saved.ssh_private_key, payload.ssh_private_key);
        assert_eq!(saved.signing_private_key, payload.signing_private_key);
    }
}

#[cfg(unix)]
mod secure_file {
    use crate::{Error, RequestId, Result, error::invalid};
    use rustix::{
        fd::OwnedFd,
        fs::{self, AtFlags, Mode, OFlags},
        process::geteuid,
    };
    use std::{
        ffi::OsString,
        fs::File,
        io::{Read, Write},
        os::unix::fs::MetadataExt,
        path::{Component, Path},
    };
    use zeroize::Zeroizing;

    fn parent(path: &Path) -> Result<(OwnedFd, OsString)> {
        let name = path
            .file_name()
            .ok_or_else(|| invalid("key path", "missing filename"))?
            .to_os_string();
        let mut dir = fs::open(
            if path.is_absolute() { "/" } else { "." },
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        for part in path.parent().unwrap_or_else(|| Path::new(".")).components() {
            match part {
                Component::RootDir | Component::CurDir => {}
                Component::Normal(part) => {
                    dir = fs::openat(
                        &dir,
                        part,
                        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                        Mode::empty(),
                    )?
                }
                _ => return Err(invalid("key path", "parent traversal is forbidden")),
            }
        }
        let stat = fs::fstat(&dir)?;
        if stat.st_uid != geteuid().as_raw() || stat.st_mode & 0o022 != 0 {
            return Err(Error::UnsafeKeyFile);
        }
        Ok((dir, name))
    }

    pub(super) fn save_new(path: &Path, bytes: &[u8]) -> Result<()> {
        let (dir, name) = parent(path)?;
        let temp = format!(".tako-key-{}", RequestId::random()?);
        let fd = fs::openat(
            &dir,
            &temp,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?;
        let result: Result<()> = (|| {
            let mut file = File::from(fd);
            fs::fchmod(&file, Mode::RUSR | Mode::WUSR)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            // linkat publishes without replacement; rename would clobber an existing key.
            fs::linkat(&dir, &temp, &dir, &name, AtFlags::empty())?;
            Ok(())
        })();
        let cleanup = fs::unlinkat(&dir, &temp, AtFlags::empty());
        result?;
        cleanup?;
        fs::fsync(&dir)?;
        Ok(())
    }

    pub(super) fn load(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
        let (dir, name) = parent(path)?;
        let fd = fs::openat(
            &dir,
            &name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let file = File::from(fd);
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.uid() != geteuid().as_raw()
            || metadata.mode() & 0o7777 != 0o600
            || metadata.nlink() != 1
        {
            return Err(Error::UnsafeKeyFile);
        }
        let mut bytes = Zeroizing::new(Vec::new());
        file.take(16 * 1024 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > 16 * 1024 {
            return Err(invalid("key file", "too large"));
        }
        Ok(bytes)
    }
}

#[cfg(not(unix))]
mod secure_file {
    use crate::{Error, Result};
    use std::path::Path;
    use zeroize::Zeroizing;
    pub(super) fn save_new(_: &Path, _: &[u8]) -> Result<()> {
        Err(Error::UnsupportedPlatform)
    }
    pub(super) fn load(_: &Path) -> Result<Zeroizing<Vec<u8>>> {
        Err(Error::UnsupportedPlatform)
    }
}
