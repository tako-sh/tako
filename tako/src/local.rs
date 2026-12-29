//! Shared local state for the CLI and the development daemon. Only opaque
//! namespace identities live in the project. JetStream owns every value.
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::OnceLock,
};
use tako_broker::Bus;
use tako_core::KvConnection;
use tako_kv::{Binding, Home, HostConfig, KvHost, StoreId};

pub fn broker() -> Result<Bus, String> {
    static BUS: OnceLock<Bus> = OnceLock::new();
    let root = match std::env::var_os("TAKO_BROKER_ROOT") {
        Some(path) => {
            let root = PathBuf::from(path);
            if !root.is_absolute() {
                return Err("TAKO_BROKER_ROOT must be an absolute path".into());
            }
            root
        }
        None => crate::paths::tako_data_dir()
            .map_err(|e| e.to_string())?
            .join("broker"),
    };
    Ok(BUS.get_or_init(|| Bus::local(root)).clone())
}

/// The registration key includes the canonical project file and environment.
/// A display name alone can be reused by an unrelated checkout.
pub fn scope(key: &str) -> String {
    format!("local-{}", hex::encode(Sha256::digest(key.as_bytes())))
}

pub fn kv_host() -> Result<KvHost, String> {
    let host = KvHost::new(HostConfig::default());
    host.attach_broker(broker()?, "development".into());
    Ok(host)
}

fn namespace(host: &KvHost, path: &Path) -> Result<StoreId, Box<dyn std::error::Error>> {
    if !path.is_absolute() {
        return Err("KV namespace metadata requires an absolute path".into());
    }
    fs::create_dir_all(path)?;
    // The CLI and daemon can open a new binding simultaneously. Serialize
    // creation through the catalog commit as well as the identity file.
    let lock = fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.join("namespace.lock"))?;
    lock.lock()?;
    let metadata = path.join("namespace");
    if !metadata.try_exists()? {
        let mut f = tempfile::NamedTempFile::new_in(path)?;
        f.write_all(tako_kv::generate_token().as_bytes())?;
        f.as_file().sync_all()?;
        f.persist_noclobber(&metadata)?;
        fs::File::open(path)?.sync_all()?;
    }
    let generation = fs::read_to_string(metadata)?;
    if generation.len() != 64 || !generation.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err("invalid local KV namespace identity".into());
    }
    let id = StoreId::parse(&format!("local-{}", &generation[..40]))?;
    host.create_namespace(&id, &generation)?;
    Ok(id)
}

#[derive(Clone, Default)]
pub struct KvBindings(HashMap<String, (StoreId, String)>);

impl KvBindings {
    /// Resolve all namespaces before publishing any new tokens. Failure leaves
    /// the running app and workers on their existing registrations.
    pub fn prepare(
        &self,
        host: &KvHost,
        paths: impl IntoIterator<Item = (String, PathBuf)>,
    ) -> Result<Self, String> {
        if !host.uses_broker() {
            return Err("local KV requires JetStream".into());
        }
        let mut next = Self::default();
        for (binding, path) in paths {
            let id = namespace(host, &path).map_err(|e| format!("KV binding {binding}: {e}"))?;
            let token = match self.0.get(&binding) {
                Some((old, token)) if *old == id => token.clone(),
                _ => tako_kv::generate_token(),
            };
            next.0.insert(binding, (id, token));
        }
        Ok(next)
    }

    pub fn install(&self, host: &KvHost, scope: &str) -> HashMap<String, KvConnection> {
        host.set_bindings(
            scope,
            self.0
                .values()
                .map(|(id, token)| Binding {
                    token_hash: tako_kv::hash_token(token),
                    store: id.clone(),
                    home: Home::Namespace,
                })
                .collect(),
        );
        self.0
            .iter()
            .map(|(name, (_, token))| (name.clone(), KvConnection::new(token)))
            .collect()
    }
}
