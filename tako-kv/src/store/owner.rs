//! One native primary can open a directory at a time. Cooperating processes
//! hold the turn lock while waiting for the current owner to close Limebase.
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use limebase::Kv;
use parking_lot::Mutex;
use tokio::runtime::Runtime;

use super::{Clock, Result, StoreError, storage, timestamp};

static RUNTIME: LazyLock<io::Result<Runtime>> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("tako-limebase")
        .enable_all()
        .build()
});

// Return None when the handle must be reopened before serving the next job.
type Call = Box<dyn FnOnce(Result<Lease>, &Runtime) -> Option<Lease> + Send>;

pub(super) enum Mutation {
    Put {
        key: String,
        value: Vec<u8>,
        ttl_ms: Option<u64>,
    },
    Delete(String),
}

enum Job {
    Call(Call),
    Write(Mutation, mpsc::SyncSender<Result<bool>>),
}

// Drain only adjacent writes. A queued read or backup establishes an ordering
// boundary. All successful replies are sent after the group's durable commit.
fn batch(
    job: Job,
    receiver: &mpsc::Receiver<Job>,
    pending: &mut Option<Job>,
    clock: &Clock,
) -> Call {
    let (first, reply) = match job {
        Job::Call(call) => return call,
        Job::Write(edit, reply) => (edit, reply),
    };
    let mut edits = vec![first];
    let mut replies = vec![reply];
    while edits.len() < 64 {
        match receiver.try_recv() {
            Ok(Job::Write(edit, reply)) => {
                edits.push(edit);
                replies.push(reply);
            }
            Ok(job) => {
                *pending = Some(job);
                break;
            }
            Err(_) => break,
        }
    }
    let clock = clock.clone();
    Box::new(move |lease, runtime| {
        let result = lease.as_ref().map_err(Clone::clone).and_then(|lease| {
            let kv = &lease.kv;
            runtime.block_on(async {
                let now = clock();
                let mut tx = kv.begin_write_at(timestamp(now)).await.map_err(storage)?;
                let mut outcomes = Vec::with_capacity(edits.len());
                for edit in edits {
                    let deleted = match edit {
                        Mutation::Put { key, value, ttl_ms } => {
                            let expires = ttl_ms.map(|ms| timestamp(now.saturating_add(ms)));
                            tx.set_item_until(&key, value, expires)
                                .await
                                .map_err(storage)?;
                            false
                        }
                        Mutation::Delete(key) => tx.remove_item(&key).await.map_err(storage)?,
                    };
                    outcomes.push(deleted);
                }
                tx.commit().await.map_err(storage)?;
                Ok(outcomes)
            })
        });
        match result {
            Ok(outcomes) => {
                for (reply, deleted) in replies.into_iter().zip(outcomes) {
                    let _ = reply.send(Ok(deleted));
                }
                lease.ok()
            }
            Err(e) => {
                for reply in replies {
                    let _ = reply.send(Err(e.clone()));
                }
                None
            }
        }
    })
}

fn contested(turn: &File) -> io::Result<bool> {
    match turn.try_lock() {
        Ok(()) => turn.unlock().map(|()| false),
        Err(fs::TryLockError::WouldBlock) => Ok(true),
        Err(fs::TryLockError::Error(error)) => Err(error),
    }
}

pub(super) struct Owner {
    sender: Mutex<Option<mpsc::SyncSender<Job>>>,
    thread: Mutex<Option<thread::JoinHandle<()>>>,
}

#[derive(Clone)]
pub(super) struct Lease {
    // The database must close before the file lock is released.
    pub(super) kv: Kv,
    lock: Arc<File>,
}

// A registered host can outlive the store directory during a server handoff.
// Keep its binding tied to the turn file it originally opened.
struct Turn {
    file: File,
    path: PathBuf,
    identity: (u64, u64),
}

impl Turn {
    fn open(root: &Path) -> io::Result<Self> {
        let path = root.join("turn");
        let file = lock_file(&path)?;
        let meta = file.metadata()?;
        Ok(Self {
            file,
            path,
            identity: (meta.dev(), meta.ino()),
        })
    }

    fn check(&self) -> Result<()> {
        match fs::metadata(&self.path) {
            Ok(meta) if (meta.dev(), meta.ino()) == self.identity => Ok(()),
            Ok(_) => Err(StoreError::Closed),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(StoreError::Closed),
            Err(e) => Err(storage(e)),
        }
    }
}

fn lock_file(path: impl AsRef<Path>) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
}

/// Remove a hosted KV directory, including backups alongside its engine.
/// Other registered processes yield their leases before removal starts.
pub fn remove_hosted_directory(directory: &Path, store: &Path) -> io::Result<()> {
    match store.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return fs::remove_dir_all(directory),
        // A failed create, interrupted delete, or legacy store may have no engine.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return fs::remove_dir_all(directory),
        Err(e) => return Err(e),
    }
    let turn = Turn::open(store)?;
    turn.file.lock()?;
    turn.check().map_err(io::Error::other)?;
    let owner = lock_file(store.join("owner"))?;
    owner.lock()?;
    turn.check().map_err(io::Error::other)?;
    fs::remove_dir_all(directory)
}

fn encryption_key(root: &Path, requested: Option<[u8; 32]>) -> Result<[u8; 32]> {
    let path = root.join("key");
    match fs::read(&path) {
        Ok(bytes) => {
            let key: [u8; 32] = bytes
                .try_into()
                .map_err(|_| storage("invalid KV encryption key"))?;
            if requested.is_some_and(|expected| key != expected) {
                return Err(storage("KV encryption key mismatch"));
            }
            return Ok(key);
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(storage(e)),
    }
    if root.join("data").try_exists().map_err(storage)? {
        return Err(storage("KV encryption key missing from existing store"));
    }
    let key = match requested {
        Some(key) => key,
        None => {
            let mut key = [0; 32];
            getrandom::fill(&mut key).map_err(storage)?;
            key
        }
    };
    let mut temp = tempfile::NamedTempFile::new_in(root).map_err(storage)?;
    temp.write_all(&key).map_err(storage)?;
    temp.as_file().sync_all().map_err(storage)?;
    temp.persist_noclobber(path).map_err(storage)?;
    File::open(root)
        .and_then(|dir| dir.sync_all())
        .map_err(storage)?;
    Ok(key)
}

impl Lease {
    // Only a native backup clones the lease. Both handles must close before
    // another process can open or remove the primary.
    fn pinned(&self) -> bool {
        Arc::strong_count(&self.lock) > 1
    }

    fn open(
        root: &Path,
        turn: &Turn,
        runtime: &Runtime,
        requested: Option<[u8; 32]>,
    ) -> Result<Self> {
        turn.file.lock().map_err(storage)?;
        let result = (|| {
            turn.check()?;
            let lock = lock_file(root.join("owner")).map_err(storage)?;
            lock.lock().map_err(storage)?;
            turn.check()?;
            let key = encryption_key(root, requested)?;
            let kv = runtime
                .block_on(Kv::open(root.join("data"), key))
                .map_err(storage)?;
            Ok(Self {
                kv,
                lock: Arc::new(lock),
            })
        })();
        turn.file.unlock().map_err(storage)?;
        result
    }

    fn restore(self, root: &Path, staged: &Path, runtime: &Runtime) -> Result<(Self, u64)> {
        use rustix::fs::{CWD, RenameFlags, renameat_with};

        let live = root.join("data");
        let restored = staged.join("data");
        let key = encryption_key(root, None)?;
        if fs::read(staged.join("key")).map_err(storage)? != key {
            return Err(storage("restored KV encryption key mismatch"));
        }
        if !restored.symlink_metadata().map_err(storage)?.is_dir()
            || !restored.join("main.db").is_file()
        {
            return Err(storage("missing restored KV database"));
        }
        // Validate the staged primary and its KV schema before touching live
        // data. Keep the owner lock and turn file stable across the exchange.
        let validated = runtime
            .block_on(Kv::open(&restored, key))
            .map_err(storage)?;
        let revision = runtime.block_on(super::revision(&validated))?;
        drop(validated);
        drop(self.kv);
        let exchange = || renameat_with(CWD, &live, CWD, &restored, RenameFlags::EXCHANGE);
        let sync = || {
            File::open(root)?.sync_all()?;
            File::open(staged)?.sync_all()
        };
        exchange().map_err(storage)?;
        let opened = sync()
            .map_err(storage)
            .and_then(|()| runtime.block_on(Kv::open(&live, key)).map_err(storage));
        match opened {
            Ok(kv) => Ok((
                Self {
                    kv,
                    lock: self.lock,
                },
                revision,
            )),
            Err(error) => {
                exchange().map_err(|rollback| {
                    storage(format!(
                        "{error}; cannot swap the prior KV database back from {}: {rollback}",
                        restored.display()
                    ))
                })?;
                sync().map_err(storage)?;
                Err(error)
            }
        }
    }
}

impl Owner {
    pub(super) fn start(root: &Path, clock: Clock) -> Result<Self> {
        Self::start_with_key(root, clock, None)
    }

    pub(super) fn start_with_key(
        root: &Path,
        clock: Clock,
        requested: Option<[u8; 32]>,
    ) -> Result<Self> {
        let previous = root.with_extension("redb");
        if !root.try_exists().map_err(storage)? && previous.try_exists().map_err(storage)? {
            return Err(storage(format!(
                "Found a previous KV store at {}. Export it with the previous Tako version, move the file aside, and import the export into Limebase.",
                previous.display()
            )));
        }
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root)
            .map_err(storage)?;
        let runtime = RUNTIME.as_ref().map_err(storage)?;
        let turn = Turn::open(root).map_err(storage)?;
        let root = root.to_owned();
        let (sender, receiver) = mpsc::sync_channel::<Job>(256);
        let (ready, opened) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("tako-kv".into())
            .spawn(move || {
                // Registration validates each store, but a server restart should
                // not retain an engine and its page cache for every idle binding.
                let check = Lease::open(&root, &turn, runtime, requested).map(drop);
                let ok = check.is_ok();
                if ready.send(check).is_err() || !ok {
                    return;
                }
                let mut lease: Option<Lease> = None;
                let mut pending = None;
                let mut last_use = Instant::now();
                loop {
                    let job = if let Some(job) = pending.take() {
                        job
                    } else if lease.is_some() {
                        match receiver.recv_timeout(Duration::from_millis(100)) {
                            Ok(job) => job,
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                // Yield promptly to another process. Otherwise keep the engine
                                // warm for a short idle period before returning its memory.
                                if !lease.as_ref().is_some_and(Lease::pinned)
                                    && (last_use.elapsed() >= Duration::from_secs(10)
                                        || contested(&turn.file).unwrap_or(true))
                                {
                                    lease = None;
                                }
                                continue;
                            }
                        }
                    } else {
                        let Ok(job) = receiver.recv() else { break };
                        job
                    };
                    let job = batch(job, &receiver, &mut pending, &clock);
                    if lease.as_ref().is_some_and(|lease| !lease.pinned()) {
                        match contested(&turn.file) {
                            Ok(true) => lease = None,
                            Ok(false) => {}
                            Err(e) => {
                                job(Err(storage(e)), runtime);
                                continue;
                            }
                        }
                    }
                    if lease.is_none() {
                        match Lease::open(&root, &turn, runtime, None) {
                            Ok(opened) => lease = Some(opened),
                            Err(e) => {
                                job(Err(e), runtime);
                                continue;
                            }
                        }
                    }
                    // A failed durable flush leaves Limebase's handle unavailable
                    // until it is reopened. Never retry the uncertain write.
                    let current = lease.take().expect("opened lease");
                    lease = job(turn.check().map(|()| current), runtime);
                    last_use = Instant::now();
                }
            })
            .map_err(storage)?;
        let owner = Self {
            sender: Mutex::new(Some(sender)),
            thread: Mutex::new(Some(thread)),
        };
        opened.recv().map_err(|_| StoreError::Closed)??;
        Ok(owner)
    }

    pub(super) fn run<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&Kv, &Runtime) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.run_with_lease(move |lease, runtime| {
            let output = operation(&lease.kv, runtime)?;
            Ok((lease, output))
        })
    }

    pub(super) fn pin_backup(&self) -> Result<Lease> {
        self.run_with_lease(|lease, _| {
            if lease.pinned() {
                return Ok((lease, Err(storage("KV backup already running"))));
            }
            Ok((lease.clone(), Ok(lease)))
        })?
    }

    pub(super) fn restore(
        &self,
        root: &Path,
        staged: &Path,
        saved: Arc<Mutex<Option<u64>>>,
    ) -> Result<()> {
        let root = root.to_owned();
        let staged = staged.to_owned();
        self.run_with_lease(move |lease, runtime| {
            if lease.pinned() {
                return Ok((lease, Err(storage("KV backup already running"))));
            }
            let (lease, revision) = lease.restore(&root, &staged, runtime)?;
            *saved.lock() = Some(revision);
            Ok((lease, Ok(())))
        })?
    }

    fn run_with_lease<T: Send + 'static>(
        &self,
        operation: impl FnOnce(Lease, &Runtime) -> Result<(Lease, T)> + Send + 'static,
    ) -> Result<T> {
        let sender = self.sender.lock().clone().ok_or(StoreError::Closed)?;
        let (reply, receive) = mpsc::sync_channel(1);
        sender
            .send(Job::Call(Box::new(move |lease, runtime| {
                match lease.and_then(|lease| operation(lease, runtime)) {
                    Ok((lease, output)) => {
                        let _ = reply.send(Ok(output));
                        Some(lease)
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                        None
                    }
                }
            })))
            .map_err(|_| StoreError::Closed)?;
        drop(sender);
        receive.recv().map_err(|_| StoreError::Closed)?
    }

    pub(super) fn mutate(&self, mutation: Mutation) -> Result<bool> {
        let sender = self.sender.lock().clone().ok_or(StoreError::Closed)?;
        let (reply, receive) = mpsc::sync_channel(1);
        sender
            .send(Job::Write(mutation, reply))
            .map_err(|_| StoreError::Closed)?;
        drop(sender);
        receive.recv().map_err(|_| StoreError::Closed)?
    }

    pub(super) fn close(&self) {
        self.sender.lock().take();
        if let Some(thread) = self.thread.lock().take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Store, system_clock};

    #[test]
    fn a_pinned_backup_allows_writes_and_keeps_the_primary_locked() {
        let root = tempfile::tempdir().unwrap();
        let live = Store::open(root.path(), system_clock()).unwrap();
        let pin = live.owner.pin_backup().unwrap();
        assert!(live.owner.pin_backup().is_err());
        assert!(live.restore_local(root.path()).is_err());
        live.put("k", b"1".to_vec(), None).unwrap();
        assert_eq!(live.get("k").unwrap().as_deref(), Some(&b"1"[..]));
        live.close();
        let lock = lock_file(root.path().join("owner")).unwrap();
        assert!(matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)));
        drop(pin);
        lock.try_lock().unwrap();
    }

    #[test]
    fn operation_failure_releases_the_engine_before_the_next_call() {
        let root = tempfile::tempdir().unwrap();
        let owner = Owner::start(root.path(), system_clock()).unwrap();
        owner
            .run(|_, _| Err::<(), _>(storage("uncertain flush")))
            .unwrap_err();

        // A warm handle could still serve the next call without its key. A
        // fresh open must validate it, even with another request queued.
        let key = root.path().join("key");
        let moved = root.path().join("saved-key");
        fs::rename(&key, &moved).unwrap();
        assert!(owner.run(|_, _| Ok(())).is_err());
        fs::rename(moved, key).unwrap();
        owner.run(|_, _| Ok(())).unwrap();
    }

    #[test]
    fn deletion_waits_for_calls_and_fences_the_retired_registration() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions");
        let path = dir.join("store");
        let old = Store::open(&path, system_clock()).unwrap();
        old.put("key", b"1".to_vec(), None).unwrap();
        let turn = lock_file(path.join("turn")).unwrap();
        thread::scope(|threads| {
            let (started, running) = mpsc::channel();
            let (finish, pending) = mpsc::channel();
            let call = threads.spawn(|| {
                old.owner.run(move |_, _| {
                    started.send(()).unwrap();
                    pending.recv().unwrap();
                    Ok(())
                })
            });
            running.recv().unwrap();
            let deletion = threads.spawn(|| remove_hosted_directory(&dir, &path));
            let deadline = Instant::now() + Duration::from_secs(5);
            while !contested(&turn).unwrap() {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(1));
            }
            assert!(path.exists());
            finish.send(()).unwrap();
            call.join().unwrap().unwrap();
            deletion.join().unwrap().unwrap();
        });
        let new = Store::open(&path, system_clock()).unwrap();
        new.put("key", b"2".to_vec(), None).unwrap();

        assert!(matches!(old.get("key"), Err(StoreError::Closed)));
        assert!(matches!(old.delete("key"), Err(StoreError::Closed)));
        assert_eq!(new.get("key").unwrap().as_deref(), Some(&b"2"[..]));
    }
}
