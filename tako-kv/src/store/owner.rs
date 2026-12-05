//! One native primary can open a directory at a time. Cooperating processes
//! hold the turn lock while waiting for the current owner to close Limebase.
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use limebase::Database;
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

type Call = Box<dyn FnOnce(Result<&Database>, &Runtime) + Send>;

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
    Box::new(move |db, runtime| {
        let result = db.and_then(|db| {
            runtime.block_on(async {
                let mut tx = db.kv_write().await.map_err(storage)?;
                let now = clock();
                let mut outcomes = Vec::with_capacity(edits.len());
                for edit in edits {
                    let deleted = match edit {
                        Mutation::Put { key, value, ttl_ms } => {
                            let expires = ttl_ms.map(|ms| timestamp(now.saturating_add(ms)));
                            tx.put(&key, value, expires).await.map_err(storage)?;
                            false
                        }
                        Mutation::Delete(key) => {
                            tx.remove(&key, timestamp(now)).await.map_err(storage)?
                        }
                    };
                    outcomes.push(deleted);
                }
                tx.commit(timestamp(now)).await.map_err(storage)?;
                Ok(outcomes)
            })
        });
        match result {
            Ok(outcomes) => {
                for (reply, deleted) in replies.into_iter().zip(outcomes) {
                    let _ = reply.send(Ok(deleted));
                }
            }
            Err(e) => {
                for reply in replies {
                    let _ = reply.send(Err(storage(&e)));
                }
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

struct Lease {
    // The database must close before the file lock is released.
    db: Database,
    _lock: File,
}

fn lock_file(path: PathBuf) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
}

fn encryption_key(root: &Path) -> Result<[u8; 32]> {
    let path = root.join("key");
    match fs::read(&path) {
        Ok(bytes) => {
            return bytes
                .try_into()
                .map_err(|_| storage("invalid KV encryption key"));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(storage(e)),
    }
    if root.join("data").try_exists().map_err(storage)? {
        return Err(storage("KV encryption key missing from existing store"));
    }
    let mut key = [0; 32];
    getrandom::fill(&mut key).map_err(storage)?;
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
    fn open(root: &Path, turn: &File, runtime: &Runtime) -> Result<Self> {
        turn.lock().map_err(storage)?;
        let result = (|| {
            let lock = lock_file(root.join("owner")).map_err(storage)?;
            lock.lock().map_err(storage)?;
            let key = encryption_key(root)?;
            let db = runtime
                .block_on(Database::open_native_local(root.join("data"), key))
                .map_err(storage)?;
            Ok(Self { db, _lock: lock })
        })();
        turn.unlock().map_err(storage)?;
        result
    }
}

impl Owner {
    pub(super) fn start(root: &Path, clock: Clock) -> Result<Self> {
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
        let turn = lock_file(root.join("turn")).map_err(storage)?;
        let root = root.to_owned();
        let (sender, receiver) = mpsc::sync_channel::<Job>(256);
        let (ready, opened) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("tako-kv".into())
            .spawn(move || {
                // Registration validates each store, but a server restart should
                // not retain an engine and its page cache for every idle binding.
                let check = Lease::open(&root, &turn, runtime).map(drop);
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
                                if last_use.elapsed() >= Duration::from_secs(10)
                                    || contested(&turn).unwrap_or(true)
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
                    if lease.is_some() {
                        match contested(&turn) {
                            Ok(true) => lease = None,
                            Ok(false) => {}
                            Err(e) => {
                                job(Err(storage(e)), runtime);
                                continue;
                            }
                        }
                    }
                    if lease.is_none() {
                        match Lease::open(&root, &turn, runtime) {
                            Ok(opened) => lease = Some(opened),
                            Err(e) => {
                                job(Err(e), runtime);
                                continue;
                            }
                        }
                    }
                    job(Ok(&lease.as_ref().expect("opened lease").db), runtime);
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
        operation: impl FnOnce(&Database, &Runtime) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let sender = self.sender.lock().clone().ok_or(StoreError::Closed)?;
        let (reply, receive) = mpsc::sync_channel(1);
        sender
            .send(Job::Call(Box::new(move |db, runtime| {
                let _ = reply.send(db.and_then(|db| operation(db, runtime)));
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
