use super::layers::Layer;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeek, ReadBuf, Take};

/// The header and ranges of the open files used for signing and sending.
pub struct Upload {
    pub header: Vec<u8>,
    pub images: Vec<UploadImage>,
    pub size: u64,
    pub expanded_size: u64,
}

pub struct UploadImage {
    file: File,
    ranges: Vec<Range<u64>>,
}

impl UploadImage {
    pub(super) fn new(file: File, size: u64, omitted: &[Layer]) -> Self {
        let mut at = 0;
        let mut ranges = Vec::new();
        for layer in omitted {
            ranges.push(at..layer.offset);
            at = layer.offset + layer.length;
        }
        ranges.push(at..size);
        Self { file, ranges }
    }

    /// Seek across omitted layers without an extra descriptor per range or
    /// temporary sparse files. Dropping the request drops the reader too.
    pub fn into_reader(self) -> impl AsyncRead + Unpin {
        ImageReader {
            file: tokio::fs::File::from_std(self.file).take(0),
            ranges: self.ranges.into_iter(),
            seeking: false,
        }
    }
}

struct ImageReader {
    file: Take<tokio::fs::File>,
    ranges: std::vec::IntoIter<Range<u64>>,
    seeking: bool,
}

impl AsyncRead for ImageReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if self.file.limit() == 0 {
            let Some(range) = self.ranges.next() else {
                return Poll::Ready(Ok(()));
            };
            Pin::new(self.file.get_mut()).start_seek(SeekFrom::Start(range.start))?;
            self.file.set_limit(range.end - range.start);
            self.seeking = true;
        }
        if self.seeking {
            ready!(Pin::new(self.file.get_mut()).poll_complete(cx))?;
            self.seeking = false;
        }
        let before = buf.filled().len();
        ready!(Pin::new(&mut self.file).poll_read(cx, buf))?;
        if buf.filled().len() == before {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Truncated image",
            )));
        }
        Poll::Ready(Ok(()))
    }
}

impl Upload {
    /// Sign exactly the bytes that will be streamed from the same descriptors.
    pub fn sha256(&mut self) -> io::Result<String> {
        let mut digest = Sha256::new();
        digest.update(&self.header);
        let mut buffer = vec![0; 128 * 1024];
        for image in &mut self.images {
            for range in &image.ranges {
                image.file.seek(SeekFrom::Start(range.start))?;
                let mut left = range.end - range.start;
                while left > 0 {
                    let n = left.min(buffer.len() as u64) as usize;
                    image.file.read_exact(&mut buffer[..n])?;
                    digest.update(&buffer[..n]);
                    left -= n as u64;
                }
            }
        }
        Ok(hex::encode(digest.finalize()))
    }
}
