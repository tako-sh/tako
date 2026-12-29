//! Disk staging shared by database snapshots, restores, and transfers.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::ServerState;

/// A work directory this old belongs to an operation that a restart or crash
/// interrupted: restores and exports finish well within it, and import and
/// export sessions expire after an hour.
const STALE_WORK_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// How often long work refreshes its directory's age, well within
/// [`STALE_WORK_AGE`].
const WORK_REFRESH: Duration = Duration::from_secs(60 * 60);
/// Free space kept on the data disk beyond restores' working files.
const DISK_RESERVE_BYTES: u64 = 256 * 1024 * 1024;

/// Disk space held for restores, resets, and transfers on disk. Several can
/// run at once, so each one checks the free space against what the others
/// still hold.
#[derive(Default)]
pub(crate) struct SnapshotSpace {
    reserved: Arc<parking_lot::Mutex<u64>>,
}

impl SnapshotSpace {
    /// Holds `needed` bytes for `purpose` until the returned reservation
    /// drops, if `available` covers them, the other reservations, and the
    /// disk reserve. Another reservation counts in full even after its files
    /// are partly written, so this errs toward refusing.
    pub(crate) fn reserve(
        &self,
        needed: u64,
        available: u64,
        purpose: &str,
    ) -> Result<SpaceReservation, String> {
        let mut reserved = self.reserved.lock();
        let required = reserved
            .saturating_add(needed)
            .saturating_add(DISK_RESERVE_BYTES);
        if available < required {
            return Err(if *reserved == 0 {
                format!(
                    "not enough free disk space for {purpose}: {required} bytes needed, {available} available"
                )
            } else {
                format!(
                    "not enough free disk space for {purpose}: {required} bytes needed, including {} held for other restores and transfers in progress; {available} available",
                    *reserved
                )
            });
        }
        *reserved = reserved.saturating_add(needed);
        Ok(SpaceReservation {
            reserved: self.reserved.clone(),
            bytes: needed,
        })
    }

    #[cfg(test)]
    pub(crate) fn reserved_bytes(&self) -> u64 {
        *self.reserved.lock()
    }
}

pub(crate) struct SpaceReservation {
    reserved: Arc<parking_lot::Mutex<u64>>,
    bytes: u64,
}

impl SpaceReservation {
    /// The completed dump has a known size, which can differ from the
    /// original estimate even for a database with no application writes.
    pub(super) fn staged(&mut self, actual: u64, available: u64) -> Result<(), String> {
        let mut reserved = self.reserved.lock();
        let others = reserved.saturating_sub(self.bytes);
        // available already reflects the file just written.
        if available < others.saturating_add(DISK_RESERVE_BYTES) {
            return Err("not enough free disk space after staging the export".into());
        }
        *reserved = others.saturating_add(actual);
        self.bytes = actual;
        Ok(())
    }
}

impl Drop for SpaceReservation {
    fn drop(&mut self) {
        let mut reserved = self.reserved.lock();
        *reserved = reserved.saturating_sub(self.bytes);
    }
}

/// Removes the work directories under `root` last modified more than
/// [`STALE_WORK_AGE`] before `now`, and returns how many it removed.
pub(crate) fn remove_stale_work_dirs(root: &Path, now: std::time::SystemTime) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| {
                now.duration_since(modified)
                    .is_ok_and(|age| age > STALE_WORK_AGE)
            });
        if stale && std::fs::remove_dir_all(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// A work directory removed when dropped.
pub(crate) struct WorkDir {
    pub path: PathBuf,
}

impl WorkDir {
    /// Marks the directory as in use now, so the cleanup of interrupted
    /// work, which goes by its age, leaves it alone. Writing a file inside
    /// does not change the directory's own modification time.
    pub(crate) fn touch(&self) {
        let touched = std::fs::File::open(&self.path).and_then(|dir| {
            dir.set_times(std::fs::FileTimes::new().set_modified(std::time::SystemTime::now()))
        });
        if let Err(error) = touched {
            tracing::debug!(path = %self.path.display(), %error, "Could not refresh a work directory's age");
        }
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub(crate) fn fresh_work_dir(
    state: &ServerState,
    id: &str,
    label: &str,
) -> Result<WorkDir, String> {
    let root = state.databases.work_dir(id);
    super::create_private_dir(&root)?;
    let path = root.join(format!(
        "{label}-{}",
        nanoid::nanoid!(12, &nanoid::alphabet::SAFE[..])
    ));
    super::create_private_dir(&path)?;
    Ok(WorkDir { path })
}

pub(crate) fn sha256_file(path: &Path) -> Result<(String, u64), String> {
    use std::io::Read;
    let mut file =
        std::fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        if read == 0 {
            break;
        }
        total += read as u64;
        hasher.update(&buffer[..read]);
    }
    Ok((hex::encode(hasher.finalize()), total))
}

/// Runs `work` while refreshing `dir`'s age every [`WORK_REFRESH`], so the
/// cleanup of interrupted work, which goes by age, leaves it alone.
pub(super) async fn keeping_fresh<T>(
    dir: &WorkDir,
    work: impl std::future::Future<Output = T>,
) -> T {
    let mut work = std::pin::pin!(work);
    let mut refresh = tokio::time::interval(WORK_REFRESH);
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            output = &mut work => return output,
            _ = refresh.tick() => dir.touch(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_dump_reconciles_only_its_own_disk_reservation() {
        let space = SnapshotSpace::default();
        let other = space.reserve(20, u64::MAX, "import").unwrap();
        let mut export = space.reserve(10, u64::MAX, "export").unwrap();
        assert!(export.staged(15, DISK_RESERVE_BYTES + 19).is_err());
        assert_eq!(space.reserved_bytes(), 30);
        export.staged(15, DISK_RESERVE_BYTES + 20).unwrap();
        assert_eq!(space.reserved_bytes(), 35);
        export.staged(4, DISK_RESERVE_BYTES + 20).unwrap();
        assert_eq!(space.reserved_bytes(), 24);
        drop(export);
        assert_eq!(space.reserved_bytes(), 20);
        drop(other);
        assert_eq!(space.reserved_bytes(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn long_work_keeps_its_directory_from_the_stale_cleanup() {
        let root = tempfile::tempdir().unwrap();
        let dir = WorkDir {
            path: root.path().join("restore-1"),
        };
        std::fs::create_dir(&dir.path).unwrap();
        let two_days_ago = std::time::SystemTime::now() - Duration::from_secs(2 * 24 * 60 * 60);
        let age_dir = |at| {
            std::fs::File::open(&dir.path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(at))
                .unwrap();
        };
        age_dir(two_days_ago);
        // Two hours of work on the paused clock.
        keeping_fresh(&dir, async {
            tokio::time::sleep(Duration::from_secs(90 * 60)).await;
            age_dir(two_days_ago);
            tokio::time::sleep(Duration::from_secs(40 * 60)).await;
        })
        .await;
        assert_eq!(
            remove_stale_work_dirs(root.path(), std::time::SystemTime::now()),
            0
        );
        assert!(dir.path.exists());
    }
}
