use std::io;

/// Leave the already connected Unix stream usable while decoding images.
/// Roka's launcher confines the process to the native ABI and disallows io_uring.
pub(super) fn deny_new_sockets() -> io::Result<()> {
    const LOAD: u32 = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    const EQUAL: u32 = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    const RETURN: u32 = libc::BPF_RET | libc::BPF_K;
    let insn = |code: u32, k, jt| libc::sock_filter {
        code: code as u16,
        jt,
        jf: 0,
        k,
    };
    let mut filter = [
        insn(LOAD, std::mem::offset_of!(libc::seccomp_data, nr) as u32, 0),
        insn(EQUAL, libc::SYS_socket as u32, 2),
        insn(EQUAL, libc::SYS_socketpair as u32, 1),
        insn(RETURN, libc::SECCOMP_RET_ALLOW, 0),
        insn(RETURN, libc::SECCOMP_RET_ERRNO | libc::EPERM as u32, 0),
    ];
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: the worker is single-threaded at startup. The prctl takes
    // integer arguments and seccomp copies the filter before returning.
    let status = unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1_u64, 0_u64, 0_u64, 0_u64) != 0 {
            return Err(io::Error::last_os_error());
        }
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            0,
            &program,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::TcpListener, os::unix::net::UnixStream, time::Duration};
    use tako_images::worker::{read_worker_frame_async, write_worker_frame_async};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn worker_decodes_over_its_unix_stream_after_disabling_new_sockets() {
        let (client, worker) = UnixStream::pair().unwrap();
        let thread = std::thread::spawn(move || {
            deny_new_sockets().unwrap();
            assert_eq!(
                TcpListener::bind("127.0.0.1:0").unwrap_err().raw_os_error(),
                Some(libc::EPERM)
            );
            tako_images::worker::serve(&worker, &worker).unwrap();
        });
        client.set_nonblocking(true).unwrap();
        let mut client = tokio::net::UnixStream::from_std(client).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            assert_eq!(client.read_u8().await.unwrap(), b'R');
            let request = serde_json::json!({
                "source_base64": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+ip1sAAAAASUVORK5CYII=",
                "source_content_type": "image/png",
                "format": "webp",
                "width": 16,
                "quality": 75,
                "limits": {
                    "max_source_bytes": 8192,
                    "max_image_width": 128,
                    "max_image_height": 128,
                    "max_decoded_pixels": 16384
                }
            });
            write_worker_frame_async(&mut client, &serde_json::to_vec(&request).unwrap())
                .await
                .unwrap();
            let response = read_worker_frame_async(&mut client).await.unwrap();
            let decoded: serde_json::Value = serde_json::from_slice(&response).unwrap();
            assert_eq!(decoded["status"], "ok", "{decoded}");
            assert_eq!(decoded["format"], "webp");
            client.shutdown().await.unwrap();
        })
        .await
        .unwrap();
        thread.join().unwrap();
    }
}
