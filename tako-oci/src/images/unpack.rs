use super::check;
use std::{
    io::{Error, ErrorKind, Result},
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

// umoci gets a synthetic, verified, local-only layout. Its only writable
// host mount is the throwaway output directory. No ambient environment,
// runtime sockets, application mounts, registry credentials or host /proc.
pub(super) fn unpack(image: &Path, output: &Path) -> Result<()> {
    let umoci = if Path::new("/usr/local/libexec/tako/umoci").try_exists()? {
        "/usr/local/libexec/tako/umoci"
    } else {
        "/usr/bin/umoci"
    };
    let version = Command::new(umoci).arg("--version").env_clear().output()?;
    let line = String::from_utf8_lossy(&version.stdout);
    let package = line.lines().next().unwrap_or_default().split('+').next();
    check(
        version.status.success()
            && matches!(
                package,
                Some("umoci version 0.6.0" | "umoci version v0.6.0")
            ),
        "requires reviewed umoci 0.6.0",
    )?;
    let bubblewrap = if Path::new("/usr/local/libexec/tako/userns/bwrap").try_exists()? {
        "/usr/local/libexec/tako/userns/bwrap"
    } else {
        "/usr/bin/bwrap"
    };
    let mut cmd = Command::new(bubblewrap);
    cmd.env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .args([
            "--unshare-net",
            "--unshare-pid",
            "--unshare-uts",
            "--unshare-ipc",
            "--new-session",
            "--die-with-parent",
            "--cap-drop",
            "ALL",
            "--cap-add",
            "CAP_CHOWN",
            "--cap-add",
            "CAP_FOWNER",
            // Preserve setgid on mapped directories after chown. File
            // set-ID bits have been stripped from every admitted layer.
            "--cap-add",
            "CAP_FSETID",
            "--cap-add",
            "CAP_DAC_OVERRIDE",
            "--ro-bind",
            umoci,
            "/umoci",
            "--ro-bind",
            "/lib",
            "/lib",
            "--ro-bind-try",
            "/lib64",
            "/lib64",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--size",
            "16777216",
            "--tmpfs",
            "/tmp",
            "--ro-bind",
        ])
        .arg(image)
        .args(["/image", "--bind"])
        .arg(output)
        .args([
            "/out",
            "--chdir",
            "/out",
            "--setenv",
            "GOMAXPROCS",
            "2",
            "--",
            "/umoci",
            "raw",
            "unpack",
            "--image",
            "/image:verified",
            "/out/rootfs",
        ]);
    let mut child = cmd.spawn()?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return check(status.success(), "sandboxed umoci unpack failed");
        }
        if start.elapsed() > Duration::from_secs(300) {
            let _ = child.kill();
            child.wait()?;
            return Err(Error::new(
                ErrorKind::TimedOut,
                "sandboxed umoci unpack timed out",
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
