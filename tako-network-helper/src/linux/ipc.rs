use super::{
    MAX_BYTES, Result, config::hex_id, files::bounded, host, require, response, root, service_user,
};
use nix::sys::socket::{
    SockType::Stream,
    getsockopt,
    sockopt::{AcceptConn, PeerCredentials, SockType},
};
use serde_json::Value;
use std::{
    env, fs,
    io::Write,
    net::Shutdown,
    os::{
        fd::FromRawFd,
        unix::{
            fs::{FileTypeExt, MetadataExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::Path,
    process,
    time::Duration,
};

const SOCKET: &str = "/run/tako-network-helper.sock";

fn parse<'a>(args: &[&'a str]) -> Result<(&'a str, &'a str)> {
    match args {
        [id, action @ ("apply" | "isolate" | "remove")] if hex_id(id, 32) => Ok((id, action)),
        _ => Err("expected NETWORK_ID apply|isolate|remove".into()),
    }
}

fn frame(bytes: &[u8]) -> Result<(&str, &str, &[u8])> {
    let bad = "invalid request frame";
    let end = bytes.iter().position(|&c| c == b'\n').ok_or(bad)?;
    let (id, action) = std::str::from_utf8(&bytes[..end])
        .map_err(|_| bad)?
        .split_once(' ')
        .ok_or(bad)?;
    parse(&[id, action]).map_err(|_| bad)?;
    let payload = &bytes[end + 1..];
    require(
        payload.len() <= MAX_BYTES && (action == "apply") != payload.is_empty(),
        bad,
    )?;
    Ok((id, action, payload))
}

fn handle(stream: &UnixStream, tako_uid: u32) -> Result<Value> {
    let uid = getsockopt(stream, PeerCredentials)?.uid();
    require(uid == 0 || uid == tako_uid, "unauthorized local caller")?;
    let request = zeroize::Zeroizing::new(bounded(stream, MAX_BYTES + 41)?);
    let (id, action, payload) = frame(&request)?;
    host::operation(id, action, tako_uid, payload)
}

pub fn serve() -> Result<()> {
    root()?;
    require(
        env::var("LISTEN_PID").ok() == Some(process::id().to_string())
            && env::var("LISTEN_FDS").as_deref() == Ok("1"),
        "systemd socket activation required",
    )?;
    let uid = service_user()?.uid.as_raw();
    // SAFETY: systemd hands ownership of descriptor 3 to this process. Verify
    // it is open before taking ownership and never pass it to host commands.
    require(
        unsafe { nix::libc::fcntl(3, nix::libc::F_SETFD, nix::libc::FD_CLOEXEC) } == 0,
        "missing activation socket",
    )?;
    let listener = unsafe { UnixListener::from_raw_fd(3) };
    require(
        getsockopt(&listener, AcceptConn)? && getsockopt(&listener, SockType)? == Stream,
        "invalid activation socket",
    )?;
    require(
        listener.local_addr()?.as_pathname() == Some(Path::new(SOCKET)),
        "invalid activation socket",
    )?;
    for stream in listener.incoming() {
        let mut stream = stream?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        let reply = response(handle(&stream, uid));
        if reply["ok"] != true {
            eprintln!("{reply}");
        }
        // A caller disconnect does not undo a completed reconciliation.
        let _ = writeln!(stream, "{reply}");
    }
    Ok(())
}

pub fn request(args: &[&str]) -> Result<Value> {
    let (id, action) = parse(args)?;
    let payload = zeroize::Zeroizing::new(if action == "apply" {
        let data = bounded(std::io::stdin(), MAX_BYTES)?;
        require(!data.is_empty(), "missing private apply payload")?;
        data
    } else {
        Vec::new()
    });
    let meta = fs::symlink_metadata(SOCKET)?;
    require(
        meta.file_type().is_socket() && meta.uid() == 0 && meta.mode() & 0o007 == 0,
        "unsafe helper socket",
    )?;
    let mut stream = UnixStream::connect(SOCKET)?;
    require(
        getsockopt(&stream, PeerCredentials)?.uid() == 0,
        "untrusted helper service",
    )?;
    stream.set_read_timeout(Some(Duration::from_secs(900)))?;
    stream.set_write_timeout(Some(Duration::from_secs(900)))?;
    writeln!(stream, "{id} {action}")?;
    stream.write_all(&payload)?;
    stream.shutdown(Shutdown::Write)?;
    let reply: Value = serde_json::from_slice(&bounded(stream, MAX_BYTES)?)?;
    require(reply["ok"].is_boolean(), "invalid helper response")?;
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::unistd::Uid;

    const ID: &str = "abababababababababababababababab";

    #[test]
    fn exact_single_request_only() {
        for action in ["isolate", "remove"] {
            let frame_bytes = format!("{ID} {action}\n");
            assert_eq!(
                frame(frame_bytes.as_bytes()).unwrap(),
                (ID, action, &[][..])
            );
        }
        for request in [
            format!("{ID} --setup\n"),
            format!("{ID} apply"),
            format!("{ID} apply\n"),
            format!("{ID} bridge\n"),
            format!("{ID} apply\n{}", "x".repeat(MAX_BYTES + 1)),
            format!("{ID}  apply\n"),
            format!("{ID} remove\n{ID} remove\n"),
            format!("{} apply\n", ID.to_uppercase()),
            "../etc apply\n".into(),
            format!("{ID} shell\n"),
        ] {
            assert!(frame(request.as_bytes()).is_err());
        }
        assert_eq!(
            frame(format!("{ID} apply\n{{}}").as_bytes()).unwrap(),
            (ID, "apply", &b"{}"[..])
        );
        assert!(frame(b"\xff\n").is_err());
        assert!(parse(&[ID, "remove", "extra"]).is_err());
        assert!(parse(&[]).is_err());
    }

    #[test]
    fn credentials_and_size_are_checked_before_dispatch() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let uid = Uid::effective().as_raw();
        if uid != 0 {
            assert_eq!(
                handle(&server, 0).unwrap_err().0,
                "unauthorized local caller"
            );
        }
        let sender =
            std::thread::spawn(move || client.write_all(&vec![b'x'; MAX_BYTES + 42]).unwrap());
        assert_eq!(
            handle(&server, uid).unwrap_err().0,
            "request or response too large"
        );
        sender.join().unwrap();
    }

    #[test]
    fn fragmented_frames_require_eof() {
        let (mut client, server) = UnixStream::pair().unwrap();
        client.write_all(ID.as_bytes()).unwrap();
        client.write_all(b" isolate\n").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let bytes = bounded(&server, 41).unwrap();
        assert_eq!(frame(&bytes).unwrap(), (ID, "isolate", &[][..]));
    }
}
