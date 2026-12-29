#[cfg(target_os = "linux")]
fn main() -> std::io::Result<()> {
    tako_server::provision_main()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    panic!("tako-provision requires Linux");
}
