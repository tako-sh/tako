//! Pass bound SDK and replay listeners through systemd's descriptor store.
//! Only the agent enables this. A restart preserves the kernel accept queue,
//! never a partially executed request or an authenticated connection.
use rustix::{
    io::{FdFlags, fcntl_setfd},
    net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketType, sendmsg, sockopt},
};
use std::{
    collections::HashMap,
    env, fs,
    io::{self, Error, IoSlice},
    mem::MaybeUninit,
    os::{
        fd::{AsFd, FromRawFd},
        linux::net::SocketAddrExt,
        unix::{
            ffi::OsStrExt,
            fs::{FileTypeExt, MetadataExt},
            net::{SocketAddr, UnixDatagram, UnixListener},
        },
    },
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

struct Store {
    address: SocketAddr,
    pending: Mutex<HashMap<PathBuf, UnixListener>>,
    ready: tokio::sync::watch::Sender<bool>,
}

static STORE: OnceLock<Store> = OnceLock::new();

fn name(path: &Path) -> io::Result<String> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_socket() {
        return Err(Error::other("invalid stored socket path"));
    }
    Ok(format!("tako-{}-{}", meta.dev(), meta.ino()))
}

/// # Safety
/// Call once in the agent, before creating threads or opening files.
/// systemd owns the activation contract for fds 3..3+LISTEN_FDS.
pub unsafe fn init() -> io::Result<()> {
    let Some(addr) = env::var_os("NOTIFY_SOCKET") else {
        return Ok(());
    };
    let address = match addr.as_bytes().strip_prefix(b"@") {
        Some(abstract_name) => SocketAddr::from_abstract_name(abstract_name)?,
        None => SocketAddr::from_pathname(addr)?,
    };
    let store = Store {
        address,
        pending: Default::default(),
        ready: tokio::sync::watch::Sender::new(false),
    };
    if env::var("LISTEN_PID").ok().as_deref() == Some(&std::process::id().to_string()) {
        let count: i32 = env::var("LISTEN_FDS")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|v| (0..=4096).contains(v))
            .ok_or_else(|| Error::other("invalid activation fd count"))?;
        let names = env::var("LISTEN_FDNAMES").unwrap_or_default();
        let mut names = names.split(':');
        for raw in 3..3 + count {
            // SAFETY: ownership of this range is transferred on exec.
            let listener = unsafe { UnixListener::from_raw_fd(raw) };
            fcntl_setfd(&listener, FdFlags::CLOEXEC)?;
            let fdname = names
                .next()
                .ok_or_else(|| Error::other("missing descriptor name"))?;
            if !fdname.starts_with("tako-")
                || sockopt::socket_type(&listener)? != SocketType::STREAM
                || !sockopt::socket_acceptconn(&listener)?
            {
                return Err(Error::other("unexpected agent descriptor"));
            }
            let addr = listener.local_addr()?;
            let path = addr
                .as_pathname()
                .ok_or_else(|| Error::other("unnamed agent socket"))?;
            if !name(path).is_ok_and(|id| id == fdname) {
                store.remove(fdname)?;
                continue;
            }
            store
                .pending
                .lock()
                .unwrap()
                .insert(path.to_owned(), listener);
        }
    }
    STORE
        .set(store)
        .map_err(|_| Error::other("agent sockets already initialized"))
}

impl Store {
    fn socket(&self) -> io::Result<UnixDatagram> {
        let socket = UnixDatagram::unbound()?;
        socket.set_nonblocking(true)?;
        socket.connect_addr(&self.address)?;
        Ok(socket)
    }
    fn remove(&self, id: &str) -> io::Result<()> {
        self.socket()?
            .send(format!("FDSTOREREMOVE=1\nFDNAME={id}").as_bytes())?;
        Ok(())
    }
}

fn send(socket: &UnixDatagram, path: &Path, listener: &UnixListener) -> io::Result<()> {
    let data = format!("FDSTORE=1\nFDNAME={}", name(path)?);
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    let fds = [listener.as_fd()];
    if !control.push(SendAncillaryMessage::ScmRights(&fds)) {
        return Err(Error::other("missing descriptor control space"));
    }
    sendmsg(
        socket,
        &[IoSlice::new(data.as_bytes())],
        &mut control,
        SendFlags::empty(),
    )?;
    Ok(())
}

pub fn enabled() -> bool {
    STORE.get().is_some()
}

pub fn take(path: &Path) -> Option<UnixListener> {
    STORE.get()?.pending.lock().unwrap().remove(path)
}

/// Return true when the pathname must survive dropping the local handle.
pub fn retain(path: &Path, listener: &UnixListener) -> io::Result<bool> {
    let Some(store) = STORE.get() else {
        return Ok(false);
    };
    send(&store.socket()?, path, listener)?;
    Ok(true)
}

pub fn forget(path: &Path) -> io::Result<()> {
    if let Some(store) = STORE.get() {
        store.pending.lock().unwrap().remove(path);
        store.remove(&name(path)?)?;
    }
    Ok(())
}

pub fn ready() {
    if let Some(store) = STORE.get() {
        store.ready.send_replace(true);
    }
}

pub async fn wait_ready() {
    if let Some(store) = STORE.get() {
        let _ = store.ready.subscribe().wait_for(|ready| *ready).await;
    }
}

#[test]
fn queued_call_reaches_successor_without_rebinding() {
    use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
    use std::{
        io::{IoSliceMut, Read, Write},
        os::unix::net::UnixStream,
    };
    let dir = env::temp_dir().join(format!("tako-fdstore-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let path = dir.join("sdk.sock");
    let (tx, rx) = UnixDatagram::pair().unwrap();
    let old = UnixListener::bind(&path).unwrap();
    send(&tx, &path, &old).unwrap();
    drop(old);
    UnixStream::connect(&path)
        .unwrap()
        .write_all(b"one")
        .unwrap();
    let mut bytes = [0; 256];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let r = recvmsg(
        &rx,
        &mut [IoSliceMut::new(&mut bytes)],
        &mut control,
        RecvFlags::CMSG_CLOEXEC,
    )
    .unwrap();
    assert_eq!(
        &bytes[..r.bytes],
        format!("FDSTORE=1\nFDNAME={}", name(&path).unwrap()).as_bytes()
    );
    let Some(RecvAncillaryMessage::ScmRights(mut fds)) = control.drain().next() else {
        panic!("missing listener")
    };
    let new = UnixListener::from(fds.next().unwrap());
    let mut data = String::new();
    new.accept().unwrap().0.read_to_string(&mut data).unwrap();
    assert_eq!(data, "one");
    fs::remove_file(path).unwrap();
    fs::remove_dir(dir).unwrap();
}
