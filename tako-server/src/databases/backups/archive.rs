//! Logical per-database backups. A conditional update of the existing holder
//! publishes one immutable, authenticated dump. A delayed writer cannot
//! overwrite another server's snapshot. Cluster PITR belongs to pgBackRest.
use super::*;
use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const CHUNK: u64 = 8 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Manifest {
    snapshot: DatabaseSnapshot,
}

struct Archive<'a> {
    remote: &'a dyn ObjectStore,
    root: String,
    cipher: Aes256Gcm,
}

impl<'a> Archive<'a> {
    fn new(
        remote: &'a dyn ObjectStore,
        stored: &StoredDatabase,
        owner: &Owner,
    ) -> Result<Self, String> {
        let key = super::super::decode_backup_key(&stored.secrets.backup_key_base64)?;
        Ok(Self {
            remote,
            root: owner.root(stored),
            cipher: Aes256Gcm::new((&key).into()),
        })
    }

    // Authenticate the database generation, snapshot and part number. An
    // object from another position or previous backup must not decrypt.
    async fn write(&self, part: &str, data: &[u8]) -> Result<(), String> {
        let path = format!("{}/snapshot/{part}", self.root);
        let mut nonce = [0u8; 12];
        getrandom::fill(&mut nonce).map_err(|e| e.to_string())?;
        let sealed = self
            .cipher
            .encrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: data,
                    aad: path.as_bytes(),
                },
            )
            .map_err(|_| "encrypt database backup")?;
        let key = ObjectPath::parse(path).map_err(|e| e.to_string())?;
        self.remote
            .put_opts(
                &key,
                [nonce.as_slice(), &sealed].concat().into(),
                object_store::PutOptions {
                    mode: object_store::PutMode::Create,
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| format!("upload database backup: {e}"))?;
        Ok(())
    }

    async fn read(&self, part: &str, limit: u64) -> Result<Vec<u8>, String> {
        let path = format!("{}/snapshot/{part}", self.root);
        let key = ObjectPath::parse(&path).map_err(|e| e.to_string())?;
        let object = self
            .remote
            .get(&key)
            .await
            .map_err(|e| format!("download database backup: {e}"))?;
        if !(28..=limit + 28).contains(&object.meta.size) {
            return Err("invalid database backup size".into());
        }
        let blob = object.bytes().await.map_err(|e| e.to_string())?;
        let nonce = Nonce::try_from(blob.get(..12).ok_or("short database backup")?)
            .map_err(|_| "invalid nonce")?;
        self.cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: &blob[12..],
                    aad: path.as_bytes(),
                },
            )
            .map_err(|_| "database backup failed authentication".into())
    }

    async fn manifest(&self) -> Result<Manifest, String> {
        let manifest: Manifest = serde_json::from_slice(&self.read("manifest", 65536).await?)
            .map_err(|e| e.to_string())?;
        if manifest.snapshot.stored_bytes == 0 {
            return Err("empty database backup".into());
        }
        Ok(manifest)
    }

    async fn upload(&self, file: &Path) -> Result<u64, String> {
        let mut file = tokio::fs::File::open(file)
            .await
            .map_err(|e| e.to_string())?;
        let bytes = file.metadata().await.map_err(|e| e.to_string())?.len();
        if bytes == 0 {
            return Err("empty database export".into());
        }
        for offset in (0..bytes).step_by(CHUNK as usize) {
            let mut data = vec![0; (bytes - offset).min(CHUNK) as usize];
            file.read_exact(&mut data)
                .await
                .map_err(|e| e.to_string())?;
            self.write(&offset.to_string(), &data).await?;
        }
        Ok(bytes)
    }

    async fn download(&self, dest: &Path, bytes: u64) -> Result<(), String> {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dest)
            .await
            .map_err(|e| e.to_string())?;
        for offset in (0..bytes).step_by(CHUNK as usize) {
            let length = (bytes - offset).min(CHUNK);
            let part = self.read(&offset.to_string(), length).await?;
            if part.len() as u64 != length {
                return Err("truncated database backup".into());
            }
            file.write_all(&part).await.map_err(|e| e.to_string())?;
        }
        file.flush().await.map_err(|e| e.to_string())
    }
}

pub(super) async fn latest(
    remote: &dyn ObjectStore,
    stored: &StoredDatabase,
    owner: &Owner,
) -> Result<Option<DatabaseSnapshot>, String> {
    if owner.suffix.is_empty() || owner.server == DELETED_HOLDER {
        return Ok(None);
    }
    let archive = Archive::new(remote, stored, owner)?;
    Ok(Some(archive.manifest().await?.snapshot))
}

pub(super) async fn save(
    state: &ServerState,
    stored: &StoredDatabase,
    remote: Arc<dyn ObjectStore>,
    mut claim: Claim,
    reason: SnapshotReason,
) -> Result<DatabaseSnapshot, String> {
    if let Some(primary) = initial_primary(state, stored).await? {
        if primary.recovery || !claim.holder.owner.suffix.is_empty() {
            return Err(format!(
                "this copy of {} cannot publish backups until it is restored",
                stored.name
            ));
        }
        clear_unrestored(state, &stored.name)?;
    }
    let previous = claim.holder.owner.clone();
    let mut next = Holder::active(Owner {
        server: state
            .databases
            .server_id()
            .unwrap_or_else(|| previous.server.clone()),
        suffix: nanoid::nanoid!(),
    });
    next.previous = claim.holder.previous.clone();
    let archive = Archive::new(remote.as_ref(), stored, &next.owner)?;
    let work = fresh_work_dir(state, &stored.name, "backup")?;
    let path = state.databases.database_path(&stored.name);
    let dump = work.path.join("backup.dump");
    let available = crate::operations::available_bytes(&work.path)?;
    let size = super::super::snapshots::size_bytes(state, stored);
    let _space = state
        .databases
        .snapshot_space
        .reserve(size, available, "the backup")?;
    let (snapshot, confirm) = keeping_fresh(&work, async {
        let dest = dump.clone();
        let confirm = if stored.engine == DatabaseEngine::Kv {
            let host = state.databases.kv.clone();
            let id = StoreId::parse(&stored.name)?;
            Some(
                tokio::task::spawn_blocking(move || host.checkpoint(&id, &dest))
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| e.to_string())?,
            )
        } else {
            tokio::task::spawn_blocking(move || tako_db::postgres::dump(&path, &dest))
                .await
                .map_err(|e| e.to_string())??;
            None
        };
        let bytes = archive.upload(&dump).await?;
        let snapshot = DatabaseSnapshot {
            id: next.owner.suffix.clone(),
            created_at_unix_secs: now_unix_secs(),
            reason,
            full: true,
            stored_bytes: bytes,
        };
        let manifest = Manifest {
            snapshot: snapshot.clone(),
        };
        archive
            .write(
                "manifest",
                &serde_json::to_vec(&manifest).map_err(|e| e.to_string())?,
            )
            .await?;
        Ok::<_, String>((snapshot, confirm))
    })
    .await?;
    claim.switch(remote.as_ref(), next).await?;
    if let Some(confirm) = confirm {
        confirm();
    }
    // Only the winner may retire the previously published snapshot.
    if !previous.suffix.is_empty()
        && !claim
            .holder
            .previous
            .as_ref()
            .is_some_and(|owner| owner.suffix == previous.suffix)
    {
        let root = ObjectPath::parse(previous.root(stored)).map_err(|e| e.to_string())?;
        use futures_util::{StreamExt, TryStreamExt};
        let paths = remote.list(Some(&root)).map_ok(|m| m.location);
        let mut removed = remote.delete_stream(paths.boxed());
        while let Some(result) = removed.next().await {
            if let Err(error) = result {
                tracing::warn!(%error,"retiring old logical backup");
                break;
            }
        }
    }
    Ok(snapshot)
}

pub(super) async fn restore(
    state: &ServerState,
    stored: &StoredDatabase,
    remote: Arc<dyn ObjectStore>,
    claim: &mut Claim,
) -> Result<serde_json::Value, String> {
    let snapshot = install(state, stored, remote, claim, Install::InPlace).await?;
    finish(state, stored, snapshot).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Install {
    InPlace,
    PrepareMove,
    AfterBrokerLoss,
}

pub(super) async fn install(
    state: &ServerState,
    stored: &StoredDatabase,
    remote: Arc<dyn ObjectStore>,
    claim: &mut Claim,
    mode: Install,
) -> Result<DatabaseSnapshot, String> {
    if claim.holder.owner.suffix.is_empty() {
        return Err(format!("No confirmed backup of {}.", stored.name));
    }
    let archive = Archive::new(remote.as_ref(), stored, &claim.holder.owner)?;
    let Manifest { snapshot } = archive.manifest().await?;
    let work = fresh_work_dir(state, &stored.name, "restore")?;
    let available = crate::operations::available_bytes(&work.path)?;
    let _space =
        state
            .databases
            .snapshot_space
            .reserve(snapshot.stored_bytes, available, "the restore")?;
    let dump = work.path.join("restore.dump");
    let stage = work.path.join("restored");
    super::super::create_private_dir(&stage)?;
    keeping_fresh(
        &work,
        with_deadline(
            TRANSFER_TIMEOUT,
            archive.download(&dump, snapshot.stored_bytes),
        ),
    )
    .await?;
    let guard = if stored.engine == DatabaseEngine::Sql {
        let id = DatabaseId::parse(&stored.name)?;
        Some(
            state
                .databases
                .host
                .pause(&id, "database is being restored")
                .await
                .map_err(|e| e.to_string())?,
        )
    } else {
        None
    };
    let fence = if guard.is_some() {
        state.fence_sql(&stored.name).await?
    } else {
        None
    };
    // A move restores on an isolated target while the source is still
    // writable. The target confirms the exact archive by CAS after install.
    if mode != Install::PrepareMove {
        let mut next = Holder::active(claim.holder.owner.clone());
        next.previous = claim.holder.previous.clone();
        claim.switch(remote.as_ref(), next).await?;
    }
    let kv = state.databases.kv.clone();
    let name = stored.name.clone();
    let generation = stored.generation.clone();
    tokio::task::spawn_blocking(move || {
        let _work = work;
        let _fence = fence;
        if let Some(guard) = guard {
            tako_db::postgres::restore(guard.path(), &dump, &stage)?;
            guard.mark_changed();
        } else if mode == Install::AfterBrokerLoss {
            kv.restore_missing_namespace(&StoreId::parse(&name)?, &generation, &dump)
                .map_err(|e| e.to_string())?;
        } else {
            kv.import(&StoreId::parse(&name)?, &dump)
                .map_err(|e| e.to_string())?;
        }
        Ok::<_, String>(())
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(snapshot)
}

pub(super) async fn finish(
    state: &ServerState,
    stored: &StoredDatabase,
    snapshot: DatabaseSnapshot,
) -> Result<serde_json::Value, String> {
    let mut warnings: Vec<String> = clear_unrestored(state, &stored.name)
        .err()
        .into_iter()
        .collect();
    // The replacement is durable. Do not roll the archive back on a
    // publication failure. The agent retries until gateways have the new login.
    if stored.engine == DatabaseEngine::Sql
        && let Err(error) = state.sync_sql_grants().await
    {
        warnings.push(format!("HA grants pending reconciliation: {error}"));
    }
    state.databases.backups.lock().insert(
        stored.name.clone(),
        BackupState {
            last_snapshot: Some(snapshot.clone()),
            ..Default::default()
        },
    );
    Ok(
        serde_json::json!({"database":stored.name,"name":stored.name,"restored":{"id":snapshot.id,"captured_at_unix_ms":snapshot.created_at_unix_secs.saturating_mul(1000)},"warnings":warnings}),
    )
}
