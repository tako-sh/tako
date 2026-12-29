//! PostgreSQL drivers expect a TCP URL. All bindings share a process-local
//! listener, with each connection forwarded to the app's mounted socket.
use std::io;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::sync::OnceLock;
use std::thread;

pub(super) fn endpoint() -> io::Result<&'static str> {
    static URL: OnceLock<Result<String, String>> = OnceLock::new();
    URL.get_or_init(|| {
        let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| e.to_string())?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        thread::Builder::new()
            .name("tako-db".into())
            .spawn(move || {
                for client in listener.incoming() {
                    let Ok(client) = client else { break };
                    let Ok(socket) = UnixStream::connect("/run/tako/db.sock") else {
                        continue;
                    };
                    let _ = thread::Builder::new().spawn(move || relay(client, socket));
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(format!("http://{addr}"))
    })
    .as_deref()
    .map_err(|e| io::Error::other(e.to_string()))
}

fn relay(mut client: TcpStream, mut socket: UnixStream) -> io::Result<()> {
    let mut from_client = client.try_clone()?;
    let mut to_socket = socket.try_clone()?;
    thread::Builder::new().spawn(move || {
        let _ = io::copy(&mut from_client, &mut to_socket);
        let _ = to_socket.shutdown(Shutdown::Write);
    })?;
    let _ = io::copy(&mut socket, &mut client);
    // A disconnected server must also wake the client reader.
    let _ = client.shutdown(Shutdown::Both);
    socket.shutdown(Shutdown::Both)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn forwards_requests_and_responses() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (socket, mut host) = UnixStream::pair().unwrap();
        let (server, _) = listener.accept().unwrap();
        let task = thread::spawn(move || relay(server, socket));
        let mut bytes = [0; 5];
        client.write_all(b"query").unwrap();
        host.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"query");
        host.write_all(b"reply").unwrap();
        client.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"reply");
        drop(host);
        task.join().unwrap().unwrap();
    }
}
