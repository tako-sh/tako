use nix::unistd::{Uid, User};
use serde_json::{Value, json};
use std::{env, io, process::ExitCode};

mod command;
mod config;
mod dns;
mod files;
mod host;
mod install;
mod ipc;
mod pipe;
mod policy;
mod routes;

const MAX_BYTES: usize = 1024 * 1024;
const STATE: &str = "/var/lib/tako-network";
const SSH: &str = "/etc/ssh/tako-network";
const WIREGUARD: &str = "/etc/wireguard/tako";

// Only explicitly classified diagnostics may cross the socket or reach the journal.
// Parser errors, command arguments, stderr and file contents can contain private keys.
#[derive(Debug)]
struct Error(String);
type Result<T> = std::result::Result<T, Error>;

impl From<&'static str> for Error {
    fn from(message: &'static str) -> Self {
        Self(message.into())
    }
}
impl From<io::Error> for Error {
    fn from(_: io::Error) -> Self {
        "invalid or unavailable host state".into()
    }
}
impl From<nix::errno::Errno> for Error {
    fn from(err: nix::errno::Errno) -> Self {
        io::Error::from(err).into()
    }
}
impl From<serde_json::Error> for Error {
    fn from(_: serde_json::Error) -> Self {
        "invalid JSON configuration".into()
    }
}

fn require(condition: bool, message: &'static str) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}

fn service_user() -> Result<User> {
    User::from_name("tako")?.ok_or("missing tako service account".into())
}

fn root() -> Result<()> {
    require(Uid::effective().is_root(), "root required")
}

fn response(result: Result<Value>) -> Value {
    result.unwrap_or_else(|e| json!({"ok":false, "error":e.0}))
}

fn dispatch(args: &[&str]) -> Result<()> {
    match args {
        ["--serve"] => ipc::serve()?,
        ["--setup", opts @ ..] => install::setup(opts)?,
        ["--reset"] => {
            host::reset()?;
            install::uninstall_ssh()?;
        }
        ["--pairing-file", path, args @ ..] => install::pairing_file(path, args)?,
        ["--enroll"] => install::enroll()?,
        ["--native-address", preferred] => println!("{}", host::native_address(preferred)?),
        ["--authorized-keys", "tako"] => {
            let keys = files::Directory::root(SSH)?.read("authorized_keys", &[0], false)?;
            print!("{keys}");
        }
        ["--authorized-keys", ..] => return Err("expected tako service account".into()),
        _ => {
            let reply = response(ipc::request(args));
            println!("{reply}");
            if reply["ok"] != true {
                return Err("network request failed".into());
            }
        }
    }
    Ok(())
}

pub fn run() -> ExitCode {
    nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o077));
    let args: Vec<_> = env::args().skip(1).collect();
    match dispatch(&args.iter().map(String::as_str).collect::<Vec<_>>()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {}", e.0);
            ExitCode::FAILURE
        }
    }
}
