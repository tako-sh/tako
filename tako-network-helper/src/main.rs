//! Linux-only host operations. Never install this binary setuid or with file capabilities.
#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    linux::run()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    panic!("tako-network-helper requires Linux");
}
