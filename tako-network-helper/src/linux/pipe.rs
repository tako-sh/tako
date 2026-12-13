//! wg's AppArmor profile permits configuration reads under /etc/wireguard.
//! Use a private FIFO there so neither private nor session keys touch disk.
use super::{Result, command::Runner, files::nonce, require};
use nix::{libc, sys::stat::Mode, unistd::mkfifo};
use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

pub fn syncconf(runner: &dyn Runner, dir: &Path, dev: &str, config: &str) -> Result<()> {
    let path = dir.join(format!(".wg-{}", nonce()?));
    let name = path.to_str().ok_or("invalid WireGuard path")?;
    mkfifo(&path, Mode::S_IRUSR | Mode::S_IWUSR)?;
    let stopped = AtomicBool::new(false);
    let result = thread::scope(|scope| {
        // wg can fail before opening the FIFO. Never block the helper on a
        // missing reader or on a partial read of a large configuration.
        let writer = scope.spawn(|| -> Result<()> {
            let start = Instant::now();
            let wait = || {
                require(
                    !stopped.load(Ordering::Relaxed) && start.elapsed() < Duration::from_secs(30),
                    "WireGuard pipe closed",
                )?;
                thread::sleep(Duration::from_millis(2));
                Ok::<_, super::Error>(())
            };
            let mut file = loop {
                match OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
                    .open(&path)
                {
                    Ok(f) => break f,
                    Err(e) if e.raw_os_error() == Some(libc::ENXIO) => wait()?,
                    Err(e) => return Err(e.into()),
                }
            };
            let mut bytes = config.as_bytes();
            while !bytes.is_empty() {
                match file.write(bytes) {
                    Ok(0) => return Err("short WireGuard write".into()),
                    Ok(n) => bytes = &bytes[n..],
                    Err(e) if e.kind() == ErrorKind::WouldBlock => wait()?,
                    Err(e) => return Err(e.into()),
                }
            }
            Ok(())
        });
        let result = runner.run(&["wg", "syncconf", dev, name]);
        stopped.store(true, Ordering::Relaxed);
        result?;
        writer.join().unwrap()
    });
    fs::remove_file(path)?;
    result
}
