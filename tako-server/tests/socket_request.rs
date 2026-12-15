use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::process::Command;

#[tokio::test]
async fn forwards_only_one_request_and_does_not_wait_for_socket_eof() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_tako-server"))
            .args(["--socket-request", "--socket"])
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"{\"command\":\"server_info\"}\n{\"command\":\"list\"}\n")
            .await
            .unwrap();
        let (socket, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(socket);
        let mut request = String::new();
        reader.read_line(&mut request).await.unwrap();
        assert_eq!(request, "{\"command\":\"server_info\"}\n");
        reader
            .get_mut()
            .write_all(b"{\"ok\":true}\n{}\n")
            .await
            .unwrap();
        let output = child.wait_with_output().await.unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"{\"ok\":true}\n");
        assert_eq!(reader.read_line(&mut request).await.unwrap(), 0);
    })
    .await
    .unwrap();
}
