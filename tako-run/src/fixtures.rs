//! Trusted fixture driver. These entry points are absent from installed builds.
use super::*;
use std::{env, io::BufRead};

impl Anchor {
    fn open(filter: &'static [u8]) -> io::Result<Self> {
        Self::with_parent(filter, delegated_parent("self")?)
    }

    fn enter(&self, name: &str) -> io::Result<PathBuf> {
        if !valid_name(name) {
            return Err(io::Error::other("invalid task name"));
        }
        self.chdir(name)?;
        Ok(self.parent.join(name))
    }

    fn launch(&self, name: &str, detached: bool) -> io::Result<i32> {
        let group = self.enter(name)?;
        let plan = Plan::read(false)?;
        let net = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open("net")?;
        if net.metadata()?.ino() == fs::metadata("/proc/self/ns/net")?.ino() {
            return Err(io::Error::other("missing private network"));
        }
        let setup = init::Setup {
            net,
            input: File::open("/dev/null")?,
            output: pipe("stdout.pipe")?,
            errors: pipe("stderr.pipe")?,
            owner: None,
        };
        if detached {
            if Path::new("job.claim").try_exists()? {
                return Err(io::Error::other("cannot replay a foreground hook"));
            }
        } else {
            lifecycle::claim_job()?;
        }
        fs::create_dir(&group)?;
        // The caller owns the leaf and all cleanup from this point, even
        // if the launcher crashes between clone and handoff.
        let leaf = configure(&group, &plan)?;
        let (pid, pidfd) = self.start(&leaf, &plan, init::Context::Init(&setup), detached)?;
        if !detached {
            let status = lifecycle::wait(&pidfd)?;
            lifecycle::record_job(status)?;
            std::process::exit(status);
        }
        lifecycle::publish(pid)?;
        Ok(pid)
    }

    fn exec(&self, name: &str, pid: i32) -> io::Result<()> {
        let group = self.enter(name)?;
        let plan = Plan::read(true)?;
        let leaf = File::open(&group)?;
        let init = lifecycle::join(&group, pid, Path::new("net"))?;
        let owner = process::pidfd_open(process::getpid(), process::PidfdFlags::empty())?;
        let (_, pidfd) = self.start(&leaf, &plan, init::Context::Exec(&init, &owner), false)?;
        std::process::exit(lifecycle::wait(&pidfd)?)
    }
}

pub fn dispatch() -> io::Result<()> {
    match env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [cmd, ..] if cmd == "serve-tasks" || cmd.starts_with("task-") => managed::dispatch(),
        [cmd] if cmd == "profile" => {
            println!(
                "{}",
                include_str!(concat!(env!("OUT_DIR"), "/seccomp.json"))
            );
            Ok(())
        }
        [cmd, name] if cmd == "run" || cmd == "job" => {
            let pid = Anchor::open(COMPACT)?.launch(name, cmd == "run")?;
            writeln!(io::stdout().lock(), "{pid}")
        }
        [cmd, name] if cmd == "state" => {
            let group = Anchor::open(COMPACT)?.enter(name)?;
            let (pid, _handle) = lifecycle::identify(&group, Path::new("net"))?;
            writeln!(io::stdout().lock(), "{pid}")
        }
        [cmd, name, pid] if cmd == "exec" => {
            Anchor::open(COMPACT)?.exec(name, pid.parse().map_err(io::Error::other)?)
        }
        [cmd] if cmd == "serve" || cmd == "serve-original" => {
            let anchor = Anchor::open(if cmd == "serve" { COMPACT } else { ORIGINAL })?;
            // Private inherited pipes. One trusted controller, no listener,
            // no path arguments or workload-provided launch options.
            let mut input = io::stdin().lock();
            let mut line = String::with_capacity(38);
            while input.by_ref().take(38).read_line(&mut line)? != 0 {
                let name = line
                    .strip_suffix('\n')
                    .ok_or_else(|| io::Error::other("invalid launch request"))?;
                let result = anchor.launch(name, true);
                process::fchdir(&anchor.work)?;
                match result {
                    Ok(pid) => writeln!(io::stdout().lock(), "{pid}")?,
                    Err(_) => writeln!(io::stdout().lock(), "error")?,
                }
                line.clear();
            }
            Ok(())
        }
        _ => Err(io::Error::other(
            "usage: tako-run run TASK|job TASK|exec TASK PID|serve|serve-original|state TASK|profile",
        )),
    }
}
