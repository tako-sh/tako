//! One bounded disk ring per task stream. The header records byte positions,
//! not physical offsets. A follower therefore distinguishes a wrap from new
//! data at the same offset, including while the daemon is restarting.
use std::{
    fs::File,
    io::{Error, Read, Result},
    os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    path::Path,
    sync::Arc,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, unix::AsyncFd};

pub(crate) const MAX: u64 = 64 * 1024 * 1024;
const BATCH: u64 = 64 * 1024;
const HEADER: u64 = 24;

struct Cursor {
    capacity: u64,
    first: u64,
    end: u64,
}

impl Cursor {
    fn read(file: &File) -> Result<Self> {
        let mut header = [0; HEADER as usize];
        file.read_exact_at(&mut header, 0)?;
        let word = |i| u64::from_le_bytes(header[i..i + 8].try_into().unwrap());
        let capacity = word(0);
        let first = word(8);
        let end = word(16);
        if !(1..=MAX).contains(&capacity) || first > end || end - first > capacity {
            return Err(Error::other("Invalid task log cursor"));
        }
        Ok(Self {
            capacity,
            first,
            end,
        })
    }

    fn segments(&self, position: u64, size: usize) -> (u64, usize) {
        let offset = position % self.capacity;
        (HEADER + offset, size.min((self.capacity - offset) as usize))
    }
}

// All locks are brief and cover only synchronous file I/O, never a socket,
// follow wait, or client write. A stopped process automatically releases them.
struct Unlock<'a>(&'a File);
impl Drop for Unlock<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn open(path: &Path, create: bool) -> Result<File> {
    let file = File::options()
        .read(true)
        .write(create)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.mode() & 0o077 != 0
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(Error::other("Unsafe task log file"));
    }
    Ok(file)
}

#[cfg(target_os = "linux")]
pub(crate) fn create(path: &Path, capacity: u64) -> Result<File> {
    let file = open(path, true)?;
    if file.metadata()?.len() == 0 {
        let mut header = [0; HEADER as usize];
        header[..8].copy_from_slice(&capacity.to_le_bytes());
        file.write_all_at(&header, 0)?;
    }
    if Cursor::read(&file)?.capacity != capacity || file.metadata()?.len() > capacity + HEADER {
        return Err(Error::other("Invalid task log capacity"));
    }
    Ok(file)
}

#[cfg(target_os = "linux")]
pub(crate) fn append(file: &File, data: &[u8]) -> Result<()> {
    file.lock()?;
    let _unlock = Unlock(file);
    let cursor = Cursor::read(file)?;
    let end = cursor
        .end
        .checked_add(data.len() as u64)
        .ok_or(Error::other("Task log cursor overflow"))?;
    // A previous interrupted write may already have retired a larger prefix.
    let first = cursor.first.max(end.saturating_sub(cursor.capacity));
    let data = &data[data.len().saturating_sub(cursor.capacity as usize)..];
    // Invalidate the portion about to be overwritten before touching payload.
    // If the writer dies here, the readable suffix still belongs to this stream.
    let retained = first.min(cursor.end);
    if retained > cursor.first {
        file.write_all_at(&retained.to_le_bytes(), 8)?;
    }
    let (at, split) = cursor.segments(end - data.len() as u64, data.len());
    file.write_all_at(&data[..split], at)?;
    file.write_all_at(&data[split..], HEADER)?;
    let mut positions = [0; 16];
    positions[..8].copy_from_slice(&first.to_le_bytes());
    positions[8..].copy_from_slice(&end.to_le_bytes());
    file.write_all_at(&positions, 8)
}

fn read(file: &File, position: Option<u64>) -> Result<(Vec<u8>, u64, bool)> {
    file.lock_shared()?;
    let _unlock = Unlock(file);
    let cursor = Cursor::read(file)?;
    let position = position
        .unwrap_or_else(|| cursor.end.saturating_sub(BATCH))
        .max(cursor.first);
    let size = cursor.end.saturating_sub(position).min(BATCH) as usize;
    let (at, split) = cursor.segments(position, size);
    let mut data = vec![0; size];
    file.read_exact_at(&mut data[..split], at)?;
    file.read_exact_at(&mut data[split..], HEADER)?;
    Ok((data, position + size as u64, file.metadata()?.nlink() != 0))
}

#[cfg(target_os = "linux")]
fn watch(path: &Path) -> Result<AsyncFd<File>> {
    use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
    let fd = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC)?;
    inotify::add_watch(
        &fd,
        path,
        WatchFlags::MODIFY | WatchFlags::ATTRIB | WatchFlags::DELETE_SELF,
    )?;
    // SAFETY: this nonblocking inotify descriptor is owned by the registration.
    Ok(unsafe { AsyncFd::register(File::from(fd)) }?)
}

#[cfg(not(target_os = "linux"))]
fn watch(_path: &Path) -> Result<AsyncFd<File>> {
    Err(Error::other("No inotify"))
}

async fn change(events: Option<&AsyncFd<File>>) -> Result<()> {
    let Some(events) = events else {
        // Reaching the per-user inotify limit must not lose a subscription.
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        return Ok(());
    };
    loop {
        let mut ready = events.readable().await?;
        if let Ok(result) = ready.try_io(|events| events.get_ref().read(&mut [0; 4096])) {
            return result.map(|_| ());
        }
    }
}

pub(crate) async fn stream(path: &Path, follow: bool) -> Result<DuplexStream> {
    let file = Arc::new(open(path, false)?);
    let events = if follow { watch(path).ok() } else { None };
    let snapshot =
        |file: Arc<File>, position| tokio::task::spawn_blocking(move || read(&file, position));
    // Subscribe before taking the first snapshot to avoid missing an exit.
    let mut batch = snapshot(file.clone(), None).await??;
    let (reader, mut writer) = tokio::io::duplex(8192);
    tokio::spawn(async move {
        loop {
            let (data, position, linked) = batch;
            if writer.write_all(&data).await.is_err() || !follow || !linked {
                return;
            }
            if data.len() < BATCH as usize {
                tokio::select! {
                    result=change(events.as_ref())=>if result.is_err(){return},
                    _=writer.read_u8()=>return,
                }
            }
            match snapshot(file.clone(), Some(position)).await {
                Ok(Ok(next)) => batch = next,
                _ => return,
            }
        }
    });
    Ok(reader)
}
