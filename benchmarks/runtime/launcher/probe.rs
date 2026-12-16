//! Static, single-threaded guest used by check.py. Build with rustc.
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

unsafe extern "C" {
    fn socket(domain: i32, kind: i32, protocol: i32) -> i32;
    fn unshare(flags: i32) -> i32;
}

fn check() {
    assert_eq!(env::var("TASK").unwrap(), "first");
    assert!(env::var_os("SENTINEL").is_none());
    assert_eq!(fs::read_to_string("/proc/self/cgroup").unwrap(), "0::/\n");
    assert_eq!(
        fs::read_to_string("/proc/sys/kernel/hostname")
            .unwrap()
            .trim(),
        "worker"
    );
    assert_eq!(
        fs::read_to_string("/run/tako-bootstrap.json").unwrap(),
        "token"
    );
    assert!(fs::write("/run/tako-bootstrap.json", "overwrite").is_err());
    assert!(fs::write("/run/tako/other", "create").is_err());
    assert!(fs::write("/unexpected", "write").is_err());
    assert!(fs::write("/proc/sys/kernel/hostname", "test").is_err());
    assert!(!Path::new("/sys").exists());
    assert!(!Path::new("/launch.json").exists());
    // read_dir itself uses one transient descriptor.
    assert_eq!(fs::read_dir("/proc/self/fd").unwrap().count(), 4);
    // SAFETY: scalar arguments only. Both operations are denied by Tako's
    // policy. Even unshare(0) must be denied and AF_ALG must not be reachable.
    unsafe {
        assert_eq!(unshare(0), -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(1));
        assert_eq!(socket(38, 5, 0), -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(1));
    }
}

fn replica() {
    // The private upper layer goes away between attempts, the volume stays.
    assert!(!Path::new("/temporary").exists());
    fs::write("/temporary", "local").unwrap();
    let id = env::var("REPLICA").unwrap();
    match fs::read_to_string("/data/id") {
        Ok(existing) => assert_eq!(existing, id),
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs::write("/data/id", id).unwrap(),
        Err(error) => panic!("reading data volume: {error}"),
    }
    // A single-task pids.max must already be active at the first instruction.
    let error = std::process::Command::new("/probe")
        .arg("child")
        .spawn()
        .unwrap_err();
    assert_eq!(error.raw_os_error(), Some(11)); // EAGAIN
    println!("ready");
    while !Path::new("/run/bench/stop").exists() {
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn proc_policy() {
    fs::write("/proc/self/comm", "tako-probe").unwrap();
    assert_eq!(
        fs::read_to_string("/proc/self/comm").unwrap().trim(),
        "tako-probe"
    );
    let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap();
    for path in [
        "/proc/bus",
        "/proc/fs",
        "/proc/irq",
        "/proc/sys",
        "/proc/sysrq-trigger",
    ] {
        if Path::new(path).try_exists().unwrap() {
            assert!(
                mounts.lines().any(|line| {
                    let mut fields = line.split_whitespace();
                    fields.nth(4) == Some(path)
                        && fields
                            .next()
                            .unwrap()
                            .split(',')
                            .any(|option| option == "ro")
                }),
                "{path} must remain read-only"
            );
        }
    }
    assert!(
        fs::OpenOptions::new()
            .write(true)
            .open("/proc/sys/kernel/hostname")
            .is_err()
    );
}

fn managed(health: bool) {
    assert!(Path::new("/sys/fs/cgroup/cgroup.procs").exists());
    assert_eq!(
        fs::read_to_string("/sys/fs/cgroup/memory.max")
            .unwrap()
            .trim(),
        "134217728"
    );
    assert_eq!(
        fs::read_to_string("/sys/fs/cgroup/pids.max")
            .unwrap()
            .trim(),
        "32"
    );
    assert_eq!(fs::read_to_string("/etc/hostname").unwrap(), "managed");
    assert_eq!(
        fs::read_to_string("/run/tako-bootstrap.json").unwrap(),
        "token"
    );
    assert!(fs::write("/run/tako-bootstrap.json", "bad").is_err());
    assert!(fs::write("/no", "x").is_err());
    assert!(Path::new("/dev/ptmx").exists());
    if health {
        proc_policy();
        let mut input = String::new();
        io::stdin().read_to_string(&mut input).unwrap();
        assert_eq!(input, "input");
        println!("ok");
        return;
    }
    if std::process::id() == 1 {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("/cache/visits")
            .unwrap()
            .write_all(b"x")
            .unwrap();
    }
    while !Path::new("/cache/stop").exists() {
        std::thread::sleep(Duration::from_millis(5));
    }
    std::process::exit(42)
}

fn main() {
    match env::args().nth(1).as_deref() {
        Some("proc-policy") => return proc_policy(),
        Some("managed-limit") => {
            // PID 1 and this exec leave 30 of 32 slots. All children
            // inherit the parent task budget, even in the exec subtree.
            let mut children = Vec::new();
            for _ in 0..32 {
                match std::process::Command::new("/probe").arg("managed").spawn() {
                    Ok(child) => children.push(child),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) => panic!("{error}"),
                }
            }
            assert_eq!(children.len(), 30);
            for mut child in children {
                child.kill().unwrap();
                child.wait().unwrap();
            }
            return;
        }
        Some("managed-tree") => {
            let mut child = std::process::Command::new("/probe")
                .arg("managed-child")
                .spawn()
                .unwrap();
            child.wait().unwrap();
            panic!("child should still be running");
        }
        Some("managed-child") => {
            fs::write("/cache/child", "started").unwrap();
            return managed(false);
        }
        Some("managed") => return managed(false),
        Some("managed-health") => return managed(true),
        _ => (),
    }
    if env::args().nth(1).as_deref() == Some("replica") {
        return replica();
    }
    check();
    match env::args().nth(1).as_deref() {
        Some("worker") => {
            assert_eq!(std::process::id(), 1);
            let mut stream = UnixStream::connect("/run/tako/sdk.sock").unwrap();
            stream.write_all(b"ready").unwrap();
            drop(stream);
            fs::write("marker", "worker").unwrap();
            println!("started");
            while !Path::new("stop").exists() {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::process::exit(42);
        }
        Some("block") => {
            println!("blocking");
            std::thread::sleep(Duration::from_secs(10));
        }
        Some("health") => {
            assert_ne!(std::process::id(), 1);
            let mut input = String::new();
            io::stdin().read_to_string(&mut input).unwrap();
            assert_eq!(input, "ping");
            assert_eq!(fs::read_to_string("marker").unwrap(), "worker");
            println!("healthy");
        }
        _ => panic!("unexpected arguments"),
    }
}
