//! Cancellable fd-3 bootstrap delivery, bounded by the instance startup timeout.

use std::io;
use std::os::fd::OwnedFd;
use tokio::{io::AsyncWriteExt, net::unix::pipe::Sender};

pub(super) struct BootstrapWriter {
    fd: OwnedFd,
    payload: Vec<u8>,
}

pub(super) fn pipe(payload: Vec<u8>) -> io::Result<(OwnedFd, BootstrapWriter)> {
    let (read, write) = io::pipe()?;
    Ok((
        read.into(),
        BootstrapWriter {
            fd: write.into(),
            payload,
        },
    ))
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
