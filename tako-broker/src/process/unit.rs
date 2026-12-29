//! The installed broker belongs to the user's service manager, not to either
//! server in a primary/standby handoff. The owner lease serializes changes.
use super::*;
use sha2::{Digest, Sha256};

pub(super) struct Unit {
    name: String,
    checked: Option<(u64, Instant)>,
    stopped: bool,
}

enum State {
    Missing,
    Running(String, Option<PathBuf>),
}

impl Unit {
    pub fn installed(id: BrokerId) -> Option<Self> {
        (std::env::var_os("TAKO_SYSTEM_SERVICES").as_deref() == Some("1".as_ref())).then(|| Self {
            name: format!("tako-broker-{}.service", id.0),
            checked: None,
            stopped: false,
        })
    }

    fn state(&self) -> Result<State> {
        let output = Command::new("systemctl")
            .args([
                "--user",
                "show",
                "--property=LoadState,ActiveState,Description,ControlGroup",
                &self.name,
            ])
            .output()?;
        let report = String::from_utf8(output.stdout)?;
        let property = |key: &str| report.lines().find_map(|line| line.strip_prefix(key));
        if property("LoadState=") == Some("not-found") {
            return Ok(State::Missing);
        }
        if !output.status.success() || property("LoadState=") != Some("loaded") {
            return Err("cannot inspect Tako broker unit".into());
        }
        let description = property("Description=")
            .filter(|s| s.starts_with("Tako broker "))
            .ok_or("unexpected owner of broker unit")?;
        if property("ActiveState=") != Some("active") {
            return Err("waiting for broker unit to settle".into());
        }
        let scope = property("ControlGroup=")
            .and_then(|s| s.strip_prefix('/'))
            .map(Path::new)
            .filter(|p| {
                p.components()
                    .all(|part| matches!(part, std::path::Component::Normal(_)))
                    && p.file_name().is_some_and(|name| name == self.name.as_str())
            })
            .map(|p| Path::new("/sys/fs/cgroup").join(p));
        Ok(State::Running(description.into(), scope))
    }

    pub fn running(&self) -> Result<Option<Option<PathBuf>>> {
        match self.state()? {
            State::Missing => Ok(None),
            State::Running(_, scope) => Ok(Some(scope)),
        }
    }

    fn stop(&mut self) -> Result<()> {
        self.checked = None;
        if !Command::new("systemctl")
            .args(["--user", "stop", &self.name])
            .status()?
            .success()
        {
            return Err("could not stop broker gracefully".into());
        }
        Ok(())
    }

    pub fn withdraw(&mut self) -> Result<()> {
        if !self.stopped {
            if let State::Running(..) = self.state()? {
                self.stop()?;
            }
            self.stopped = true;
            self.checked = None;
        }
        Ok(())
    }

    pub fn ensure(&mut self, root: &Path, generation: u64, config: &str) -> Result<()> {
        if self
            .checked
            .is_some_and(|(g, at)| g == generation && at.elapsed() < Duration::from_secs(15))
        {
            return Ok(());
        }
        self.stopped = false;
        let current = self.state()?;
        if matches!(current, State::Running(..))
            && self.checked.is_some_and(|(g, _)| g == generation)
        {
            self.checked = Some((generation, Instant::now()));
            return Ok(());
        }
        let binary = PathBuf::from("/usr/local/libexec/tako/nats-server");
        #[cfg(test)]
        let binary = std::env::var_os("TEST_NATS")
            .map(PathBuf::from)
            .unwrap_or(binary);
        let mut hash = Sha256::new();
        use std::io::Read;
        let mut exe = fs::File::open(&binary)?;
        let mut buf = [0; 65536];
        loop {
            let n = exe.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
        }
        hash.update(root.as_os_str().as_encoded_bytes());
        let desired = format!("Tako broker {}", hex::encode(hash.finalize()));
        if !matches!(&current, State::Running(version, _) if version == &desired) {
            // Validate the replacement before interrupting an active writer.
            let path = write_config(root, config, Some(&binary))?;
            if matches!(current, State::Running(..)) {
                self.stop()?;
            }
            if !Command::new("systemd-run")
                .args([
                    "--user",
                    "--quiet",
                    "--collect",
                    "--service-type=exec",
                    "--unit",
                    &self.name,
                    "--description",
                    &desired,
                    "--working-directory",
                ])
                .arg(root)
                .args([
                    "--setenv=GOMAXPROCS=2",
                    "--property=Restart=on-failure",
                    "--property=RestartSec=2",
                    "--property=NoNewPrivileges=yes",
                    "--property=KillSignal=SIGTERM",
                    "--property=TimeoutStopSec=90s",
                    "--property=SendSIGKILL=no",
                    "--",
                ])
                .arg(binary)
                .arg("-c")
                .arg(path)
                .status()?
                .success()
            {
                return Err("could not start Tako broker unit".into());
            }
        }
        self.checked = Some((generation, Instant::now()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn takeover_preserves_the_writer_until_version_or_placement_changes() {
        // Isolate the fake user manager and PATH from concurrent broker tests.
        if let Some(dir) = std::env::var_os("TEST_MANAGER_DIR") {
            let root = Path::new(&dir);
            let log = || fs::read_to_string(root.join("operations")).unwrap();
            let owner = || Unit::installed(BrokerId(1)).unwrap();
            owner().ensure(root, 1, "valid").unwrap();
            owner().ensure(root, 1, "valid").unwrap();
            assert_eq!(log(), "start\n");
            fs::OpenOptions::new()
                .append(true)
                .open(root.join("nats-server"))
                .unwrap()
                .write_all(b"# next\n")
                .unwrap();
            assert!(owner().ensure(root, 1, "invalid").is_err());
            assert_eq!(log(), "start\n");
            owner().ensure(root, 1, "valid").unwrap();
            assert_eq!(log(), "start\nstop\nstart\n");
            owner().withdraw().unwrap();
            owner().withdraw().unwrap();
            assert_eq!(log(), "start\nstop\nstart\nstop\n");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for (name, script) in [
            (
                "systemctl",
                r#"
cd "$TEST_MANAGER_DIR"
case "$2" in
show) if test -e version; then
    printf 'LoadState=loaded\nActiveState=active\nDescription=%s\n' "$(cat version)"
  else echo LoadState=not-found; exit 4; fi;;
stop) mv version stopped; echo stop >>operations;;
*) exit 1;;
esac"#,
            ),
            (
                "systemd-run",
                r#"
cd "$TEST_MANAGER_DIR"
case "$*" in *KillSignal=SIGTERM*SendSIGKILL=no*) ;; *) exit 1;; esac
while test "$1" != "--description"; do shift; done
echo "$2" >version
echo start >>operations"#,
            ),
            ("nats-server", r#"! grep -q invalid "$3""#),
        ] {
            let path = root.join(name);
            fs::write(&path, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        assert!(Command::new(std::env::current_exe().unwrap())
            .args(["--exact","process::unit::tests::takeover_preserves_the_writer_until_version_or_placement_changes"])
            .env("TEST_MANAGER_DIR", root)
            .env("TEST_NATS", root.join("nats-server"))
            .env("TAKO_SYSTEM_SERVICES","1")
            .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
            .status().unwrap().success());
        assert!(root.join("stopped").is_file());
    }
}
