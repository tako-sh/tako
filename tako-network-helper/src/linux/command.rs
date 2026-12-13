//! Fixed commands, clean environment, bounded output and sanitized errors.
use super::{Error, MAX_BYTES, Result, files::bounded};
use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";

pub trait Runner {
    fn available(&self, name: &str) -> bool;
    fn execute(&self, args: &[&str], input: &str) -> Result<String>;

    fn run(&self, args: &[&str]) -> Result<String> {
        self.execute(args, "")
    }
    fn list(&self, args: &[&str]) -> Result<Vec<Value>> {
        Ok(serde_json::from_str(&self.run(args)?)?)
    }
    fn active(&self, service: &str) -> Result<bool> {
        Ok(self
            .run(&[
                "systemctl",
                "show",
                service,
                "--property=ActiveState",
                "--value",
            ])?
            .trim()
            == "active")
    }
}

pub struct Commands;

fn label(args: &[&str]) -> &'static str {
    match args {
        ["ip", "link", "add", ..] => "WireGuard interface creation",
        ["ip", "link", ..] => "network interface configuration",
        ["ip", "-6", "address", ..] => "IPv6 address configuration",
        ["ip", "-6", "route", ..] => "IPv6 route configuration",
        ["nft", "-f", ..] => "network firewall configuration",
        ["wg", "show", ..] => "WireGuard inventory",
        ["wg", "pubkey", ..] => "WireGuard public key derivation",
        ["wg", "syncconf", ..] => "WireGuard configuration",
        ["wg", "set", ..] => "WireGuard session revocation",
        ["resolvectl", ..] => "resolvectl",
        ["systemctl", ..] => "systemctl",
        ["ufw", ..] => "ufw",
        ["firewall-cmd", ..] => "firewall-cmd",
        _ => "network inventory",
    }
}

fn failure(args: &[&str], code: i32, stderr: &str) -> Error {
    if args.starts_with(&["ip", "link", "add"]) && stderr.contains("Unknown device type") {
        return "host kernel does not support WireGuard interfaces".into();
    }
    if args.starts_with(&["wg", "syncconf"]) && stderr.starts_with("fopen: Permission denied") {
        return "WireGuard configuration file access denied; check host security policy".into();
    }
    let reason =
        if stderr.contains("Operation not permitted") || stderr.contains("Permission denied") {
            "permission denied".into()
        } else {
            format!("exit {code}")
        };
    Error(format!("{} failed ({reason})", label(args)))
}

impl Runner for Commands {
    fn available(&self, name: &str) -> bool {
        PATH.split(':').any(|dir| {
            Path::new(dir)
                .join(name)
                .metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
    }

    fn execute(&self, args: &[&str], input: &str) -> Result<String> {
        let unavailable = || Error(format!("{} unavailable or timed out", label(args)));
        let mut child = Command::new(args[0])
            .args(&args[1..])
            .current_dir("/")
            .env_clear()
            .env("PATH", PATH)
            .env("LC_ALL", "C")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| unavailable())?;
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        thread::scope(|scope| {
            let writer = scope.spawn(move || stdin.write_all(input.as_bytes()));
            let output = scope.spawn(move || bounded(stdout, MAX_BYTES));
            let diagnostic = scope.spawn(move || bounded(stderr, MAX_BYTES));
            let start = Instant::now();
            let status = loop {
                match child.try_wait() {
                    Ok(Some(status)) => break status,
                    Ok(None) if start.elapsed() < Duration::from_secs(30) => {
                        thread::sleep(Duration::from_millis(5))
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(unavailable());
                    }
                }
            };
            let stderr = diagnostic.join().unwrap()?;
            if !status.success() {
                return Err(failure(
                    args,
                    status.code().unwrap_or(-1),
                    &String::from_utf8_lossy(&stderr),
                ));
            }
            writer.join().unwrap()?;
            String::from_utf8(output.join().unwrap()?)
                .map_err(|_| "invalid host command output".into())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_expose_input_or_stderr() {
        for (args, message, expected) in [
            (
                &["ip", "link", "add"][..],
                "Unknown device type. secret",
                "host kernel does not support WireGuard interfaces",
            ),
            (
                &["nft", "-f", "-"],
                "Operation not permitted: secret",
                "network firewall configuration failed (permission denied)",
            ),
            (
                &["wg", "pubkey"],
                "invalid key secret",
                "WireGuard public key derivation failed (exit 1)",
            ),
            (
                &["wg", "syncconf", "dev", "/private/path"],
                "fopen: Permission denied: secret",
                "WireGuard configuration file access denied; check host security policy",
            ),
        ] {
            assert_eq!(failure(args, 1, message).0, expected);
        }
        let error = Commands
            .execute(&["sh", "-c", "cat >&2; exit 1"], "secret")
            .unwrap_err();
        assert_eq!(error.0, "network inventory failed (exit 1)");
        assert_eq!(Commands.run(&["pwd"]).unwrap(), "/\n");
        assert!(
            Commands
                .run(&["head", "-c", "1048577", "/dev/zero"])
                .is_err()
        );
    }
}
