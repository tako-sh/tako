use super::*;
use nix::{sys::stat::Mode, unistd::mkfifo};
use std::os::unix::fs::symlink;
use tempfile::tempdir;

#[test]
fn enrollment_is_idempotent_and_preserves_existing_keys_and_neighbors() {
    let tmp = tempdir().unwrap();
    let dir = Directory::fixture(tmp.path());
    let ssh = tmp.path().join(".ssh");
    let auth = ssh.join("authorized_keys");
    let enroll = |key: &[u8]| append_key(&dir, Uid::effective(), key);
    enroll(b"ssh-ed25519 first").unwrap();
    assert_eq!(fs::metadata(&ssh).unwrap().mode() & 0o777, 0o700);
    for _ in 0..2 {
        enroll(b"ssh-ed25519 next").unwrap();
    }
    assert_eq!(
        fs::read_to_string(&auth).unwrap(),
        "ssh-ed25519 first\nssh-ed25519 next\n"
    );
    assert_eq!(auth.metadata().unwrap().mode() & 0o777, 0o600);
    let mut entries: Vec<_> = fs::read_dir(tmp.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    entries.sort();
    assert_eq!(entries, [std::ffi::OsString::from(".ssh")]);
    assert!(enroll(b"ssh-ed25519 foo\ninjected").is_err());
    fs::set_permissions(&ssh, Permissions::from_mode(0o777)).unwrap();
    assert!(enroll(b"key").is_err());
}

#[test]
fn enrollment_rejects_symlinks_hardlinks_fifos_and_oversized_files() {
    let tmp = tempdir().unwrap();
    let dir = Directory::fixture(tmp.path());
    let uid = Uid::effective();
    let ssh = tmp.path().join(".ssh");
    let auth = ssh.join("authorized_keys");
    let victim = tmp.path().join("victim");
    fs::write(&victim, "untouched").unwrap();
    let enroll = || append_key(&dir, uid, b"new key");
    symlink(tmp.path(), &ssh).unwrap();
    assert!(enroll().is_err());
    fs::remove_file(&ssh).unwrap();
    fs::create_dir(&ssh).unwrap();
    for kind in ["symlink", "hardlink", "fifo", "oversized"] {
        match kind {
            "symlink" => symlink(&victim, &auth).unwrap(),
            "hardlink" => fs::hard_link(&victim, &auth).unwrap(),
            "fifo" => mkfifo(&auth, Mode::S_IRWXU).unwrap(),
            _ => File::create(&auth)
                .unwrap()
                .set_len(MAX_BYTES as u64 + 1)
                .unwrap(),
        }
        assert!(enroll().is_err());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
        fs::remove_file(&auth).unwrap();
    }
}

#[test]
fn private_files_must_be_bounded_and_owner_only() {
    let tmp = tempdir().unwrap();
    let dir = Directory::fixture(tmp.path());
    let uid = Uid::effective().as_raw();
    dir.replace("desired.json", b"{}", 0o600).unwrap();
    assert_eq!(dir.read("desired.json", &[uid], true).unwrap(), "{}");
    dir.replace("desired.json", b"public", 0o644).unwrap();
    assert!(dir.read("desired.json", &[uid], true).is_err());
    assert!(
        dir.replace("desired.json", &vec![0; MAX_BYTES + 1], 0o600)
            .is_err()
    );
    assert_eq!(dir.read("desired.json", &[uid], false).unwrap(), "public");
}

#[test]
fn ssh_policy_inspects_nested_includes_and_preserves_distribution_links() {
    let tmp = tempdir().unwrap();
    let dir = Directory::fixture(tmp.path());
    let parts = tmp.path().join("sshd_config.d");
    fs::create_dir(&parts).unwrap();
    let config = tmp.path().join("sshd_config");
    let original = "Include sshd_config.d/*.conf\n";
    fs::write(&config, original).unwrap();
    let target = tmp.path().join("crypto");
    let link = parts.join("crypto.conf");
    symlink(&target, &link).unwrap();
    let install = || ssh_policy(Policy::Install, tmp.path(), &dir, |_| true);
    for directive in [
        "AuthorizedKeysCommand /usr/custom %u",
        "AuthorizedKeysCommand=\"/etc/keys\"",
    ] {
        fs::write(
            &target,
            format!("Match User tako Address 10.1.1.1\n  {directive}\n"),
        )
        .unwrap();
        assert!(
            install()
                .unwrap_err()
                .0
                .contains("existing AuthorizedKeysCommand")
        );
        assert_eq!(fs::read_to_string(&config).unwrap(), original);
        assert!(!parts.join(POLICY_FILE).exists());
    }
    fs::write(&target, "Ciphers aes256-ctr\n").unwrap();
    fs::hard_link(&target, tmp.path().join("client-crypto")).unwrap();
    fs::set_permissions(&target, Permissions::from_mode(0o666)).unwrap();
    assert!(install().is_err());
    fs::set_permissions(&target, Permissions::from_mode(0o644)).unwrap();
    install().unwrap();
    assert!(link.is_symlink());
    assert_eq!(fs::read_to_string(link).unwrap(), "Ciphers aes256-ctr\n");
}

#[test]
fn ssh_policy_migrates_generated_files_but_rolls_back_on_invalid_configuration() {
    let tmp = tempdir().unwrap();
    let dir = Directory::fixture(tmp.path());
    let parts = tmp.path().join("sshd_config.d");
    fs::create_dir(&parts).unwrap();
    let config = tmp.path().join("sshd_config");
    let policy = parts.join(POLICY_FILE);
    let original = "AuthorizedKeysFile .ssh/authorized_keys\n";
    fs::write(&config, original).unwrap();
    let install = |ok| ssh_policy(Policy::Install, tmp.path(), &dir, |_| ok);
    assert!(
        install(false)
            .unwrap_err()
            .0
            .contains("original policy restored")
    );
    assert!(!policy.exists());
    fs::write(&policy, "admin policy").unwrap();
    assert!(install(true).is_err());
    assert_eq!(fs::read_to_string(&policy).unwrap(), "admin policy");
    fs::write(&policy, POLICY).unwrap();
    assert!(install(false).is_err());
    assert_eq!(fs::read_to_string(&config).unwrap(), original);
    assert_eq!(fs::read_to_string(&policy).unwrap(), POLICY);
    install(true).unwrap();
    install(true).unwrap();
    assert_eq!(
        fs::read_to_string(&config).unwrap(),
        format!("Include {}\n{original}", policy.display())
    );
    assert_eq!(fs::read_to_string(&policy).unwrap(), POLICY);
    let linked = tmp.path().join("linked");
    fs::hard_link(&config, &linked).unwrap();
    assert!(install(true).is_err());
    fs::remove_file(&config).unwrap();
    symlink(&linked, &config).unwrap();
    assert!(install(true).is_err());
    assert!(config.is_symlink());
}

#[test]
fn removal_restores_the_host_ssh_config_and_leaves_admin_changes_alone() {
    let tmp = tempdir().unwrap();
    let dir = Directory::fixture(tmp.path());
    let parts = tmp.path().join("sshd_config.d");
    fs::create_dir(&parts).unwrap();
    let config = tmp.path().join("sshd_config");
    let policy = parts.join(POLICY_FILE);
    let original = "Port 22\n";
    fs::write(&config, original).unwrap();
    ssh_policy(Policy::Install, tmp.path(), &dir, |_| true).unwrap();
    let edited = format!("{}LogLevel INFO\n", fs::read_to_string(&config).unwrap());
    fs::write(&config, &edited).unwrap();
    let remove = |valid| ssh_policy(Policy::Remove, tmp.path(), &dir, |_| valid);
    assert!(remove(false).is_err());
    assert_eq!(fs::read_to_string(&config).unwrap(), edited);
    assert_eq!(fs::read_to_string(&policy).unwrap(), POLICY);
    fs::write(&policy, "admin policy").unwrap();
    assert!(remove(true).is_err());
    assert_eq!(fs::read_to_string(&policy).unwrap(), "admin policy");
    assert_eq!(fs::read_to_string(&config).unwrap(), edited);
    fs::write(&policy, POLICY).unwrap();
    remove(true).unwrap();
    remove(true).unwrap();
    assert!(!policy.exists());
    assert_eq!(
        fs::read_to_string(config).unwrap(),
        "Port 22\nLogLevel INFO\n"
    );
}

#[test]
fn real_sshd_preserves_match_specific_key_files() {
    let sshd = "/usr/sbin/sshd";
    if !Path::new(sshd).exists() {
        return;
    }
    let tmp = tempdir().unwrap();
    let dir = Directory::fixture(tmp.path());
    let parts = tmp.path().join("sshd_config.d");
    fs::create_dir(&parts).unwrap();
    let key = tmp.path().join("hostkey");
    assert!(
        Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&key)
            .status()
            .unwrap()
            .success()
    );
    let config = tmp.path().join("sshd_config");
    fs::write(
        &config,
        format!(
            "HostKey {}\nInclude {}/*.conf\nAuthorizedKeysFile .ssh/authorized_keys\n",
            key.display(),
            parts.display()
        ),
    )
    .unwrap();
    fs::write(parts.join("admin.conf"),"Match User tako Address 203.0.113.0/24\n AuthorizedKeysFile /etc/admin-keys/remote\nMatch User tako Host secure.example\n AuthorizedKeysFile /etc/admin-keys/host\nMatch User root\n AuthorizedKeysFile /etc/admin-keys/root\nMatch all\n").unwrap();
    let original = fs::read(&config).unwrap();
    let valid = |path: &Path| {
        Command::new(sshd)
            .args(["-t", "-f"])
            .arg(path)
            .status()
            .unwrap()
            .success()
    };
    ssh_policy(Policy::Install, tmp.path(), &dir, valid).unwrap();
    for (user, host, addr, file) in [
        ("tako", "localhost", "203.0.113.1", "/etc/admin-keys/remote"),
        (
            "tako",
            "secure.example",
            "127.0.0.1",
            "/etc/admin-keys/host",
        ),
        ("tako", "localhost", "127.0.0.1", ".ssh/authorized_keys"),
        ("root", "localhost", "127.0.0.1", "/etc/admin-keys/root"),
    ] {
        let output = Command::new(sshd)
            .args(["-T", "-f"])
            .arg(&config)
            .arg("-C")
            .arg(format!("user={user},host={host},addr={addr}"))
            .output()
            .unwrap();
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        let command = if user == "tako" {
            "/usr/local/libexec/tako/tako-network --authorized-keys %u"
        } else {
            "none"
        };
        assert!(text.contains(&format!("authorizedkeyscommand {command}\n")));
        assert!(text.contains(&format!("authorizedkeysfile {file}\n")));
    }
    ssh_policy(Policy::Remove, tmp.path(), &dir, valid).unwrap();
    assert_eq!(fs::read(config).unwrap(), original);
    assert!(!parts.join(POLICY_FILE).exists());
}

#[test]
fn pairing_handoff_is_exclusive_private_and_cleans_up_failed_issuance() {
    let tmp = tempdir().unwrap();
    let dir = Directory::fixture(tmp.path());
    let path = tmp.path().join("token");
    assert!(dir.create_exclusive("token", |_| Ok(())).is_err());
    assert!(!path.exists());
    assert!(
        dir.create_exclusive("token", |mut f| {
            f.write_all(b"partial")?;
            Err("issuance failed".into())
        })
        .is_err()
    );
    assert!(!path.exists());
    dir.create_exclusive("token", |mut f| {
        f.write_all(b"issued")?;
        Ok(())
    })
    .unwrap();
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    for name in ["token", "link"] {
        if name == "link" {
            symlink(&path, tmp.path().join(name)).unwrap();
        }
        assert!(
            dir.create_exclusive(name, |_| panic!("must not run issuer"))
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), b"issued");
    }
}
