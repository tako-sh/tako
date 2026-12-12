//! Experimental rootfs preparation. Only run from a private work directory
//! in a mapped, unprivileged user namespace and a private mount namespace.
//! The caller supplies a trusted manifest digest, never a mutable image tag.
mod admission;

use rustix::{
    fs::{self as sys, Mode, OFlags, RenameFlags, ResolveFlags},
    mount::{self, MountFlags, UnmountFlags},
    process::{getegid, geteuid},
};
use std::{
    ffi::CString,
    fs::{self, File},
    io::{Error, ErrorKind, Result},
    os::unix::fs::MetadataExt,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn check(ok: bool, message: &'static str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(Error::new(ErrorKind::InvalidData, message))
    }
}

struct Mapping {
    uid: String,
    gid: String,
}

fn ranges(map: &str) -> Result<Vec<std::ops::Range<u64>>> {
    map.lines()
        .map(|line| {
            let values = line
                .split_ascii_whitespace()
                .map(str::parse::<u64>)
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Error::other)?;
            let [inner, outer, size] = values[..] else {
                return Err(Error::other("invalid user namespace mapping"));
            };
            check(
                outer > 0 && size > 0 && size <= u32::MAX as u64 && inner <= u32::MAX as u64 - size,
                "requires a user namespace mapped to unprivileged host IDs",
            )?;
            Ok(inner..inner + size)
        })
        .collect()
}

impl Mapping {
    fn current() -> Result<Self> {
        let uid = fs::read_to_string("/proc/self/uid_map")?;
        let gid = fs::read_to_string("/proc/self/gid_map")?;
        check(
            geteuid().is_root()
                && getegid().is_root()
                && [&uid, &gid]
                    .into_iter()
                    .all(|map| ranges(map).is_ok_and(|r| r.iter().any(|v| v.contains(&0)))),
            "run as mapped root in an unprivileged user namespace",
        )?;
        Ok(Self { uid, gid })
    }

    fn identity(&self, pin: &str) -> String {
        format!("0\n{pin}\nuid\n{}gid\n{}", self.uid, self.gid)
    }
}

// umoci gets a synthetic, verified, local-only layout. Its only writable
// host mount is the throwaway output directory. No ambient environment,
// runtime sockets, application mounts, registry credentials or host /proc.
fn unpack(image: &Path, output: &Path) -> Result<()> {
    let version = Command::new("/usr/bin/umoci")
        .arg("--version")
        .env_clear()
        .output()?;
    let line = String::from_utf8_lossy(&version.stdout);
    let package = line.lines().next().unwrap_or_default().split('+').next();
    check(
        version.status.success() && package == Some("umoci version 0.6.0"),
        "requires reviewed umoci 0.6.0",
    )?;
    let mut cmd = Command::new("/usr/bin/bwrap");
    cmd.env_clear()
        .stdin(Stdio::null())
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
            "/usr/bin/umoci",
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
        if start.elapsed() > Duration::from_secs(120) {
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

fn prepare(layout: &Path, pin: &str, map: &Mapping) -> Result<()> {
    let stage = tempfile::tempdir_in(".")?;
    let image = stage.path().join("image");
    let output = stage.path().join("prepared");
    fs::create_dir(&output)?;
    admission::stage(layout, &image, pin, map)?;
    unpack(&image, &output)?;
    check(
        fs::symlink_metadata(output.join("rootfs"))?.is_dir(),
        "expected a rootfs directory",
    )?;
    fs::write(output.join("identity"), map.identity(pin))?;
    sys::renameat_with(
        sys::CWD,
        &output,
        sys::CWD,
        "prepared",
        RenameFlags::NOREPLACE,
    )?;
    Ok(())
}

// The callback must wait for every consumer before returning. Its argument
// is a root for a trusted runtime, never a host path prefix for image reads.
fn with_overlay<T>(action: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    let temp = tempfile::Builder::new()
        .prefix("instance-")
        .tempdir_in(".")?;
    let name = temp
        .path()
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| Error::other("invalid temporary directory"))?;
    let target = temp.path().join("rootfs");
    for path in ["upper", "work", "rootfs"] {
        fs::create_dir(temp.path().join(path))?;
    }
    let opts = CString::new(format!(
        "lowerdir=prepared/rootfs,upperdir={name}/upper,workdir={name}/work,userxattr"
    ))
    .map_err(Error::other)?;
    mount::mount(
        "overlay",
        &target,
        "overlay",
        MountFlags::NODEV | MountFlags::NOSUID,
        opts.as_c_str(),
    )?;
    // Never let a recursive TempDir cleanup cross a live mount on failure.
    let root = temp.keep();
    let result = action(&target);
    mount::unmount(&target, UnmountFlags::empty())?;
    fs::remove_dir_all(root)?;
    result
}

pub fn run(args: &[String]) -> Result<()> {
    let map = Mapping::current()?;
    let here = File::open(".")?;
    let meta = here.metadata()?;
    check(
        meta.uid() == 0 && meta.mode() & 0o777 == 0o700,
        "expected private, owned work directory",
    )?;
    match args {
        [verb, layout, pin] if verb == "prepare" => {
            here.try_lock()?;
            prepare(Path::new(layout), pin, &map)
        }
        [verb, pin, separator, program, rest @ ..] if verb == "overlay" && separator == "--" => {
            here.try_lock_shared()?;
            check(
                fs::read_to_string("prepared/identity")? == map.identity(pin),
                "wrong manifest or ID mapping",
            )?;
            sys::openat2(
                &here,
                "prepared/rootfs",
                OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
            )?;
            with_overlay(|path| {
                let status = Command::new(program)
                    .args(rest)
                    .env("TAKO_BENCH_ROOTFS", path.canonicalize()?)
                    .status()?;
                check(status.success(), "trusted overlay consumer failed")
            })
        }
        _ => Err(Error::other(
            "expected layers prepare LAYOUT SHA256 or layers overlay SHA256 -- TRUSTED_HOST_COMMAND ...",
        )),
    }
}
