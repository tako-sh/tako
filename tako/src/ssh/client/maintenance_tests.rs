use super::tako::INSTALL_SERVER_SCRIPT;

fn helper_body(name: &str) -> &str {
    INSTALL_SERVER_SCRIPT
        .split_once(&format!("cat > \"$helper_dir/{name}.new\" <<'EOF'\n"))
        .unwrap_or_else(|| panic!("missing staged {name} helper"))
        .1
        .split_once("\nEOF")
        .unwrap()
        .0
}

#[test]
fn maintenance_helpers_reject_extra_arguments_before_touching_host() {
    for (name, arguments) in [
        ("service", vec!["refresh"]),
        ("service", vec!["restart", "unexpected"]),
        ("service", vec!["rollback", "unexpected"]),
        ("service", vec!["implode", "unexpected"]),
        ("service", vec!["configure", "80", "443", "unexpected"]),
        (
            "service",
            vec!["configure", "80;touch /tmp/unwanted", "443"],
        ),
        ("service", vec!["configure", "0", "443"]),
        ("service", vec!["configure", "80", "80"]),
    ] {
        let output = std::process::Command::new("sh")
            .args(["-c", helper_body(name), name])
            .args(arguments)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).starts_with("error: "));
    }
}

#[test]
fn only_the_updater_identity_can_switch_installed_releases() {
    let script = INSTALL_SERVER_SCRIPT;
    assert!(!script.contains("NOPASSWD"));
    assert!(!script.contains("/etc/sudoers.d/"));
    assert!(
        script.contains("runuser -u tako-updater -- /usr/local/libexec/tako/tako-updater seed")
    );
    assert!(script.contains("User=tako-updater"));
    assert!(script.contains("ReadWritePaths=/var/lib/tako-updater"));
    assert!(script.contains("action.id !== \"org.freedesktop.systemd1.manage-units\""));
    assert!(!helper_body("service").contains("download"));
}
