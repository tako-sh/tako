use std::{
    path::Path,
    process::{Child, Command},
    time::{Duration, Instant},
};

pub struct Proxy(pub Child);

impl Proxy {
    pub fn start(data_dir: &Path, http: u16, https: u16) -> Self {
        let start = Instant::now();
        while !data_dir.join("proxy.sock").exists() {
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "agent never published its proxy feed"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tako-proxy"));
        cmd.arg("--data-dir")
            .arg(data_dir)
            .arg("--http-port")
            .arg(http.to_string())
            .arg("--https-port")
            .arg(https.to_string())
            .args(["--metrics-port", "0"]);
        super::apply_coverage_env(&mut cmd);
        Self(cmd.spawn().expect("spawn tako-proxy"))
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
