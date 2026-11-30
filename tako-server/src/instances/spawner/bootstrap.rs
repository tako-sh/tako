//! Cancellable fd-3 bootstrap delivery, bounded by the instance startup timeout.

use std::io;
use std::os::fd::{FromRawFd, OwnedFd};
use tokio::{io::AsyncWriteExt, net::unix::pipe::Sender};

pub(super) struct BootstrapWriter {
    fd: OwnedFd,
    payload: Vec<u8>,
}

pub(super) fn pipe(payload: Vec<u8>) -> io::Result<(OwnedFd, BootstrapWriter)> {
    let mut fds = [0; 2];
    // SAFETY: fds has space for both descriptors returned by pipe.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pipe returned unique descriptors owned by this function.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    tako_spawn::set_cloexec(&write)?;
    Ok((read, BootstrapWriter { fd: write, payload }))
}

impl BootstrapWriter {
    pub(super) async fn write(self) -> io::Result<()> {
        // Tokio sets only the parent writer nonblocking. SDK readers retain blocking fd 3.
        let mut writer = Sender::from_owned_fd(self.fd)?;
        let mut remaining = self.payload.as_slice();
        while !remaining.is_empty() {
            match writer.write(remaining).await {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => remaining = &remaining[n..],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}
