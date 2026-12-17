//! A client identity: a joined device's keys and network profile in one
//! string, for machines that keep no state between runs, such as CI.

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::{Profile, Result};
use crate::config::LocalNetwork;

pub(crate) const ENV: &str = "TAKO_CLIENT_IDENTITY";
const PREFIX: &str = "tako-identity-v0-";
/// GitHub limits a secret to 48 KiB.
const MAX_BYTES: usize = 48 * 1024;
// Bound expansion independently of the compressed environment-variable limit.
const MAX_JSON_BYTES: usize = super::MAX_JSON_BYTES + 64 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Contents {
    profile: Profile,
    /// The device's key file, as `LocalDeviceKeys` stores it.
    keys: Zeroizing<String>,
}

pub(crate) fn is_identity(value: &str) -> bool {
    value.trim().starts_with("tako-identity-")
}

/// Package an active joined device as an identity.
pub(crate) fn encode(alias: &LocalNetwork) -> Result<Zeroizing<String>> {
    let profile = super::load_profile(alias)?;
    if !matches!(profile, Profile::Active { .. }) {
        return Err("The new client has not been admitted yet".into());
    }
    let keys = Zeroizing::new(std::fs::read_to_string(super::keys_path(
        &profile.request().request_id,
    )?)?);
    encode_contents(&Contents { profile, keys })
}

const Z85: &[u8; 85] =
    b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ.-:+=^!/*?&<>()[]{}@%$#";

/// Compact ASCII85/Z85 encoding: 25% expansion instead of base64's 33%, keeping
/// a three-member identity inside a 48 KiB secret after PQ signatures.
fn z85_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(4) * 5);
    for chunk in bytes.chunks(4) {
        let mut buf = [0u8; 4];
        buf[4 - chunk.len()..].copy_from_slice(chunk);
        let mut value = u32::from_be_bytes(buf) as u64;
        let mut digits = [0u8; 5];
        for digit in digits.iter_mut().rev() {
            *digit = Z85[(value % 85) as usize];
            value /= 85;
        }
        let keep = chunk.len() + 1;
        out.push_str(std::str::from_utf8(&digits[5 - keep..]).unwrap());
    }
    out
}

fn z85_decode(value: &str) -> Option<Vec<u8>> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() * 4 / 5);
    for chunk in bytes.chunks(5) {
        if chunk.len() < 2 {
            return None;
        }
        let mut decoded = 0u64;
        for &byte in chunk {
            let digit = Z85.iter().position(|&candidate| candidate == byte)? as u64;
            decoded = decoded.checked_mul(85)?.checked_add(digit)?;
        }
        let width = chunk.len() - 1;
        if decoded >= 1u64 << (width * 8) {
            return None;
        }
        let big_endian = (decoded as u32).to_be_bytes();
        out.extend_from_slice(&big_endian[4 - width..]);
    }
    Some(out)
}

const PACKED_BASE64_MARKER: u8 = 0x01;

/// JSON text contains large base64 signature and key strings. General-purpose
/// compression sees their 6-bit alphabet as mostly random bytes, so pack
/// canonical runs into raw bytes first and restore them after decompression.
fn pack_base64(json: &[u8]) -> Vec<u8> {
    let engine = base64::engine::general_purpose::STANDARD;
    let mut packed = Vec::with_capacity(json.len());
    let mut index = 0;
    while index < json.len() {
        if !json[index].is_ascii_alphanumeric() && !matches!(json[index], b'+' | b'/' | b'=') {
            packed.push(json[index]);
            index += 1;
            continue;
        }
        let start = index;
        while index < json.len()
            && (json[index].is_ascii_alphanumeric() || matches!(json[index], b'+' | b'/' | b'='))
        {
            index += 1;
        }
        let run = &json[start..index];
        let packed_ok = run.len() >= 32
            && engine
                .decode(run)
                .ok()
                .filter(|bytes| engine.encode(bytes).as_bytes() == run)
                .inspect(|bytes| {
                    packed.push(PACKED_BASE64_MARKER);
                    let mut length = bytes.len();
                    while length >= 0x80 {
                        packed.push((length as u8 & 0x7f) | 0x80);
                        length >>= 7;
                    }
                    packed.push(length as u8);
                    packed.extend_from_slice(bytes);
                })
                .is_some();
        if !packed_ok {
            packed.extend_from_slice(run);
        }
    }
    packed
}

fn unpack_base64(packed: &[u8], limit: usize) -> Option<Vec<u8>> {
    let engine = base64::engine::general_purpose::STANDARD;
    let mut json = Vec::with_capacity(packed.len() * 4 / 3);
    let mut index = 0;
    while index < packed.len() {
        if packed[index] != PACKED_BASE64_MARKER {
            json.push(packed[index]);
            index += 1;
            if json.len() > limit {
                return None;
            }
            continue;
        }
        index += 1;
        let mut length = 0usize;
        let mut shift = 0u32;
        loop {
            let byte = *packed.get(index)?;
            index += 1;
            length = length.checked_add(((byte & 0x7f) as usize) << shift)?;
            if byte & 0x80 == 0 {
                break;
            }
            shift = shift.checked_add(7)?;
            if shift >= usize::BITS {
                return None;
            }
        }
        let bytes = packed.get(index..index.checked_add(length)?)?;
        index += length;
        let encoded = engine.encode(bytes);
        if json.len().saturating_add(encoded.len()) > limit {
            return None;
        }
        json.extend_from_slice(encoded.as_bytes());
    }
    Some(json)
}

fn record_denies(revocation: &tako_network::Revocation, member: &tako_network::Member) -> bool {
    revocation.target == member.device_id
        || revocation.wg_fingerprint == member.request.wg_public_key.fingerprint()
        || member
            .request
            .ssh_public_key
            .fingerprint()
            .is_ok_and(|fingerprint| revocation.ssh_fingerprint == fingerprint)
}

/// Drop revoked records that no remaining member, trusted server pin, or
/// current device depends on, so a profile with admission history still fits
/// a CI secret. Cycles among dropped revoked records do not retain them.
fn trim_revoked_leaves(profile: &mut Profile) {
    let Profile::Active { profile } = profile else {
        return;
    };
    let original = profile.snapshot.clone();
    let revoked: std::collections::BTreeSet<_> = original
        .members
        .iter()
        .filter(|member| {
            original
                .revocations
                .iter()
                .any(|revocation| record_denies(revocation, member))
        })
        .map(|member| member.device_id.clone())
        .collect();
    let mut keep: std::collections::BTreeSet<_> = original
        .members
        .iter()
        .filter(|member| !revoked.contains(&member.device_id))
        .map(|member| member.device_id.clone())
        .collect();
    keep.extend(profile.trusted_servers.keys().cloned());
    if let Ok(current) = profile.request.device_id_for(&original.network.id) {
        keep.insert(current);
    }
    loop {
        let mut progress = false;
        let kept_members: Vec<_> = original
            .members
            .iter()
            .filter(|member| keep.contains(&member.device_id))
            .collect();
        for member in kept_members {
            for dependency in std::iter::once(&member.signed_by).chain(member.approved_by.iter()) {
                if original
                    .members
                    .iter()
                    .any(|other| &other.device_id == dependency)
                    && keep.insert(dependency.clone())
                {
                    progress = true;
                }
            }
        }
        let revocation_ids: std::collections::BTreeSet<_> = original
            .revocations
            .iter()
            .filter(|revocation| {
                original.members.iter().any(|member| {
                    keep.contains(&member.device_id) && record_denies(revocation, member)
                })
            })
            .map(|revocation| revocation.id.clone())
            .collect();
        for revocation in original
            .revocations
            .iter()
            .filter(|revocation| revocation_ids.contains(&revocation.id))
        {
            for dependency in [&revocation.signed_by, &revocation.by] {
                if original
                    .members
                    .iter()
                    .any(|member| &member.device_id == dependency)
                    && keep.insert(dependency.clone())
                {
                    progress = true;
                }
            }
        }
        if !progress {
            break;
        }
    }
    let mut snapshot = original.clone();
    snapshot
        .members
        .retain(|member| keep.contains(&member.device_id));
    let revocation_ids: std::collections::BTreeSet<_> = original
        .revocations
        .iter()
        .filter(|revocation| {
            original
                .members
                .iter()
                .any(|member| keep.contains(&member.device_id) && record_denies(revocation, member))
        })
        .map(|revocation| revocation.id.clone())
        .collect();
    snapshot
        .revocations
        .retain(|revocation| revocation_ids.contains(&revocation.id));
    snapshot
        .acks
        .retain(|ack| revocation_ids.contains(&ack.revocation) && keep.contains(&ack.server));
    let trimmed = snapshot.members.len() < original.members.len()
        || snapshot.revocations.len() < original.revocations.len()
        || snapshot.acks.len() < original.acks.len();
    if trimmed && snapshot.validate().is_ok() {
        profile.snapshot = snapshot;
    }
}

fn encode_contents(contents: &Contents) -> Result<Zeroizing<String>> {
    let mut profile = contents.profile.clone();
    trim_revoked_leaves(&mut profile);
    let contents = Contents {
        profile,
        keys: contents.keys.clone(),
    };
    let json = Zeroizing::new(serde_json::to_vec(&contents)?);
    if json.len() > MAX_JSON_BYTES {
        return Err("Client identity is too large".into());
    }
    // A profile repeats enrollment records and server pins. Compression preserves
    // all validation material while keeping PQ identities usable as CI secrets.
    // This is an encoding, not encryption: the entire identity remains secret.
    let packed = Zeroizing::new(pack_base64(&json));
    let compressed = Zeroizing::new(zstd::stream::encode_all(&packed[..], 22)?);
    let identity = Zeroizing::new(format!("{PREFIX}{}", z85_encode(&compressed)));
    if identity.len() > MAX_BYTES {
        return Err(format!(
            "The identity is {} KiB, more than the 48 KiB a GitHub secret holds. Use an invitation instead.",
            identity.len() / 1024
        )
        .into());
    }
    Ok(identity)
}

/// Store an identity in the current network state, like a joined device,
/// naming its network `alias` on this machine.
pub(crate) fn store(value: &str, alias: Option<&str>) -> Result<LocalNetwork> {
    store_keys_and_profile(value, alias).map(|(local, _)| local)
}

/// The network an identity belongs to, without storing anything.
pub(crate) fn network_of(value: &str) -> Result<tako_network::NetworkDescriptor> {
    Ok(decode(value)?.profile.snapshot().network.clone())
}

fn decode(value: &str) -> Result<Contents> {
    if value.len() > MAX_BYTES {
        return Err("Client identity is too large".into());
    }
    let encoded = value
        .trim()
        .strip_prefix(PREFIX)
        .ok_or("Unsupported Tako client identity format")?;
    let compressed = Zeroizing::new(z85_decode(encoded).ok_or("Client identity is malformed")?);
    let packed = Zeroizing::new(
        zstd::bulk::decompress(&compressed, MAX_JSON_BYTES)
            .map_err(|_| "Client identity is malformed or expands beyond its limit")?,
    );
    let json = Zeroizing::new(
        unpack_base64(&packed, MAX_JSON_BYTES)
            .ok_or("Client identity is malformed or expands beyond its limit")?,
    );
    Ok(serde_json::from_slice(&json).map_err(|_| "Client identity is malformed")?)
}

/// [`store`], also returning the path of the stored key file.
fn store_keys_and_profile(
    value: &str,
    alias: Option<&str>,
) -> Result<(LocalNetwork, std::path::PathBuf)> {
    let contents = decode(value)?;
    let path = super::keys_path(&contents.profile.request().request_id)?;
    super::private_directory(path.parent().ok_or("Invalid key path")?)?;
    match std::fs::read_to_string(&path) {
        Ok(existing) if existing == *contents.keys => {}
        Ok(_) => return Err("A different key is already stored for this identity".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            super::write_bytes(&path, contents.keys.as_bytes(), false)?;
        }
        Err(error) => return Err(error.into()),
    }
    // Saving checks that the profile and the keys belong to the same device.
    Ok((super::save_profile_as(&contents.profile, alias)?, path))
}

/// While alive, this process keeps its network state in a private temporary
/// directory instead of the Tako home. Dropping it removes the directory.
pub(crate) struct TemporaryState {
    _directory: tempfile::TempDir,
}

impl TemporaryState {
    pub(crate) fn new() -> Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("tako-identity-")
            .tempdir()?;
        super::private_directory(directory.path())?;
        crate::paths::set_network_state_dir(Some(directory.path().to_path_buf()));
        Ok(Self {
            _directory: directory,
        })
    }
}

/// The temporary directory is removed when `_directory` drops, after this.
impl Drop for TemporaryState {
    fn drop(&mut self) {
        crate::paths::set_network_state_dir(None);
    }
}

/// `TAKO_CLIENT_IDENTITY` as the process started, once [`take_from_env`] ran.
static TAKEN: std::sync::OnceLock<Option<std::ffi::OsString>> = std::sync::OnceLock::new();

/// Move `TAKO_CLIENT_IDENTITY` out of the environment, so build, install and
/// other child commands never inherit the identity's private keys.
///
/// # Safety
///
/// Call before any other thread starts: it changes the process environment.
pub(crate) unsafe fn take_from_env() {
    let value = std::env::var_os(ENV);
    if value.is_some() {
        // SAFETY: the caller guarantees no other thread reads the environment.
        unsafe {
            scrub_initial_value(ENV);
            std::env::remove_var(ENV);
        }
    }
    let _ = TAKEN.set(value);
}

/// Overwrite `name`'s value where it is stored. Removing a variable only drops
/// it from the `environ` array; the process's initial environment block keeps
/// the bytes, and processes of the same user can read that block
/// (`/proc/<pid>/environ` on Linux, `KERN_PROCARGS2` on macOS).
///
/// # Safety
///
/// No other thread may read or change the environment.
#[cfg(unix)]
unsafe fn scrub_initial_value(name: &str) {
    let Ok(name) = std::ffi::CString::new(name) else {
        return;
    };
    // SAFETY: getenv returns null or a NUL-terminated string that this
    // process owns, and nothing else reads the environment meanwhile.
    unsafe {
        let value = libc::getenv(name.as_ptr());
        if !value.is_null() {
            std::ptr::write_bytes(value, 0, libc::strlen(value));
        }
    }
}

#[cfg(not(unix))]
unsafe fn scrub_initial_value(_name: &str) {}

/// `TAKO_CLIENT_IDENTITY` as this process received it, for passing on to a child
/// `tako` process only, never to project code.
pub(crate) fn from_env() -> Option<std::ffi::OsString> {
    match TAKEN.get() {
        Some(taken) => taken.clone(),
        None => std::env::var_os(ENV),
    }
}

/// Use `TAKO_CLIENT_IDENTITY` for this process when it is set. The keys stay
/// in a private temporary directory and never reach the Tako home.
pub(crate) fn activate_from_env() -> Result<Option<TemporaryState>> {
    let value = from_env();
    let Some(value) = value else {
        return Ok(None);
    };
    let value = Zeroizing::new(
        value
            .into_string()
            .map_err(|_| format!("{ENV} is not valid text"))?,
    );
    if value.trim().is_empty() {
        return Ok(None);
    }
    let state = TemporaryState::new()?;
    let (_, keys) =
        store_keys_and_profile(&value, None).map_err(|error| format!("{ENV}: {error}"))?;
    *ACTIVE_KEYS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(keys);
    Ok(Some(state))
}

/// The key file of the identity [`activate_from_env`] stored for this process.
static ACTIVE_KEYS: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);

/// Whether this process acts as a client identity from `TAKO_CLIENT_IDENTITY`.
pub(crate) fn is_active() -> bool {
    ACTIVE_KEYS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .is_some()
}

/// Take the active identity's key file off disk until the returned guard
/// resumes or drops. `None` when no identity is active.
pub(crate) fn suspend_keys() -> Result<Option<SuspendedKeys>> {
    let path = ACTIVE_KEYS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    path.map(SuspendedKeys::take).transpose()
}

/// A key file taken off disk. [`SuspendedKeys::resume`] writes it back; so
/// does dropping the guard on an early return.
#[must_use = "resume the keys before signing requests again"]
pub(crate) struct SuspendedKeys {
    path: std::path::PathBuf,
    keys: Option<Zeroizing<Vec<u8>>>,
}

impl SuspendedKeys {
    fn take(path: std::path::PathBuf) -> Result<Self> {
        let keys = Zeroizing::new(std::fs::read(&path)?);
        std::fs::remove_file(&path)?;
        Ok(Self {
            path,
            keys: Some(keys),
        })
    }

    pub(crate) fn resume(mut self) -> Result<()> {
        self.restore()
    }

    fn restore(&mut self) -> Result<()> {
        match self.keys.take() {
            Some(keys) => super::write_bytes(&self.path, &keys, false),
            None => Ok(()),
        }
    }
}

impl Drop for SuspendedKeys {
    fn drop(&mut self) {
        if let Err(error) = self.restore() {
            tracing::warn!("Could not restore the client identity's keys: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ci_identity_round_trip_fits_with_three_members_and_pq_certificates() {
        use tako_network::{DeviceKind, LocalDeviceKeys, MemberKind, ServerIdentity};

        let directory = tempfile::tempdir().unwrap();
        let fixture = crate::network::tests::fixture();
        let Profile::Active { mut profile } = fixture.profile else {
            unreachable!()
        };
        // Use the actual server certificate/key sizes, not the small classical
        // certificate used by the generic CLI fixture.
        profile
            .snapshot
            .members
            .retain(|member| matches!(member.kind, MemberKind::Laptop));
        let server = ServerIdentity::prepare(
            directory.path().join("server"),
            profile.snapshot.network.id.clone(),
            "server".parse().unwrap(),
            "192.0.2.1:51820".parse().unwrap(),
            fixture.keys.ssh_public_key().unwrap(),
            22,
            443,
        )
        .unwrap();
        let owner = profile.snapshot.network.initial_admin.clone();
        crate::network::tests::add_member(
            &mut profile.snapshot,
            server.keys(),
            server.request().clone(),
            MemberKind::Server(server.server_info().clone()),
            Some(owner.clone()),
            &fixture.keys,
            owner.clone(),
        );
        profile.trusted_servers = std::collections::BTreeMap::from([(
            server.request().device_id.as_ref().unwrap().clone(),
            server.server_info().clone(),
        )]);
        let keys = LocalDeviceKeys::generate().unwrap();
        let request = keys
            .enrollment_request(
                Some(profile.snapshot.network.id.clone()),
                DeviceKind::Laptop,
                "ci".parse().unwrap(),
            )
            .unwrap();
        crate::network::tests::add_member(
            &mut profile.snapshot,
            &keys,
            request.clone(),
            MemberKind::Laptop,
            Some(owner.clone()),
            &fixture.keys,
            owner,
        );
        profile.request = request;
        let key_path = directory.path().join("ci.keys");
        keys.save_new(&key_path).unwrap();
        let contents = Contents {
            profile: Profile::Active { profile },
            keys: Zeroizing::new(std::fs::read_to_string(key_path).unwrap()),
        };
        contents.profile.validate(&keys).unwrap();
        let json = Zeroizing::new(serde_json::to_vec(&contents).unwrap());
        assert!(
            json.len().div_ceil(3) * 4 > MAX_BYTES,
            "old uncompressed encoding must exceed the secret limit"
        );
        let encoded = encode_contents(&contents).unwrap();
        assert!(encoded.len() <= MAX_BYTES);
        let decoded = decode(&encoded).unwrap();
        assert_eq!(*decoded.keys, *contents.keys);
        assert_eq!(
            serde_json::to_value(&decoded.profile).unwrap(),
            serde_json::to_value(&contents.profile).unwrap()
        );
        let imported_path = directory.path().join("imported.keys");
        crate::network::write_bytes(&imported_path, decoded.keys.as_bytes(), false).unwrap();
        let imported_keys = LocalDeviceKeys::load(&imported_path).unwrap();
        decoded.profile.validate(&imported_keys).unwrap();
        decoded
            .profile
            .validate_for_storage(&imported_keys)
            .unwrap();

        // The stored private PQ signing key must match, even when every other
        // private key and the signed public profile are unchanged.
        let other_path = directory.path().join("other.keys");
        LocalDeviceKeys::generate()
            .unwrap()
            .save_new(&other_path)
            .unwrap();
        let other: serde_json::Value =
            serde_json::from_slice(&std::fs::read(other_path).unwrap()).unwrap();
        let mut changed: serde_json::Value = serde_json::from_str(&decoded.keys).unwrap();
        changed["signing_private_key"] = other["signing_private_key"].clone();
        crate::network::write_bytes(&imported_path, &serde_json::to_vec(&changed).unwrap(), true)
            .unwrap();
        let mismatched = LocalDeviceKeys::load(&imported_path).unwrap();
        assert!(decoded.profile.validate_for_storage(&mismatched).is_err());
        assert!(decoded.profile.validate(&mismatched).is_err());
    }

    #[test]
    fn identity_decoding_bounds_input_and_expansion_and_rejects_broken_frames() {
        assert!(decode(&"x".repeat(MAX_BYTES + 1)).is_err());
        assert!(decode("tako-identity-v0-0").is_err());
        for bytes in [
            b"not zstd".to_vec(),
            zstd::bulk::compress(b"{}", 3).unwrap(),
        ] {
            let value = format!("{PREFIX}{}", z85_encode(&bytes));
            assert!(decode(&value).is_err());
        }
        let oversized = zstd::bulk::compress(&vec![b' '; MAX_JSON_BYTES + 1], 3).unwrap();
        let value = format!("{PREFIX}{}", z85_encode(&oversized));
        assert!(value.len() < MAX_BYTES);
        assert!(decode(&value).is_err());
    }

    // Re-runs this test in a child whose initial environment holds a fake
    // identity, as a `tako` process started with one would.
    #[cfg(target_os = "linux")]
    #[test]
    fn taken_identity_leaves_no_copy_in_the_initial_environment() {
        const SECRET: &str = "fake-identity-private-key";
        if std::env::var_os("TAKO_TEST_IDENTITY_CHILD").is_some() {
            // SAFETY: this child runs only this test, which touches the
            // environment from this thread alone.
            unsafe { take_from_env() };
            let initial = std::fs::read("/proc/self/environ").unwrap();
            assert!(std::env::var_os(ENV).is_none());
            assert!(
                !initial
                    .windows(SECRET.len())
                    .any(|window| window == SECRET.as_bytes()),
                "the identity is still readable from /proc/<pid>/environ"
            );
            assert_eq!(from_env().as_deref(), Some(std::ffi::OsStr::new(SECRET)));
            return;
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "network::identity::tests::taken_identity_leaves_no_copy_in_the_initial_environment",
                "--test-threads=1",
            ])
            .env("TAKO_TEST_IDENTITY_CHILD", "1")
            .env(ENV, SECRET)
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn suspended_keys_are_off_disk_for_child_processes_until_resumed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("network-keys").join("request.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "private keys").unwrap();
        let absent_in_child = || {
            std::process::Command::new("sh")
                .args(["-c", "test ! -e \"$1\"", "sh"])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        };

        let suspended = SuspendedKeys::take(path.clone()).unwrap();
        assert!(absent_in_child());
        suspended.resume().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "private keys");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "restored keys stay private");
        }

        // An early return restores them too.
        let failed = || -> Result<()> {
            let _suspended = SuspendedKeys::take(path.clone())?;
            assert!(absent_in_child());
            Err("build failed".into())
        };
        assert!(failed().is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "private keys");

        // Without an identity there is nothing to suspend.
        assert!(!is_active());
        assert!(suspend_keys().unwrap().is_none());
    }

    #[test]
    fn identities_and_invitations_are_told_apart_by_prefix() {
        assert!(is_identity("  tako-identity-v0-abc"));
        assert!(!is_identity("tako-invite-abc"));
        let error = store("tako-identity-unsupported-abc", None)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("Unsupported Tako client identity format"),
            "{error}"
        );
        let error = store("tako-identity-v0-~", None).unwrap_err().to_string();
        assert!(error.contains("malformed"), "{error}");
    }
}
