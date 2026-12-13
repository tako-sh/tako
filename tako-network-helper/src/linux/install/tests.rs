use super::*;
use nix::{sys::stat::Mode, unistd::mkfifo};
use std::os::unix::fs::symlink;
use tempfile::tempdir;

#[test]
fn enrollment_is_idempotent_and_preserves_existing_keys_and_neighbors() {
    let tmp = tempdir().unwrap();
    let dir = Directory::fixture(tmp.path());
    let management = tmp.path().join("management-authorized-keys");
    let ssh = tmp.path().join(".ssh");
    let auth = ssh.join("authorized_keys");
    let enroll = |key: &[u8]| append_key(&dir, &dir, Uid::effective(), key);
    enroll(b"ssh-ed25519 first").unwrap();
    assert_eq!(fs::read(&auth).unwrap(), fs::read(&management).unwrap());
    assert_eq!(fs::metadata(&ssh).unwrap().mode() & 0o777, 0o700);
    fs::write(&management, "existing management").unwrap();
    symlink(&management, ssh.join("unrelated")).unwrap();
    for _ in 0..2 {
        enroll(b"ssh-ed25519 next").unwrap();
    }
    assert_eq!(
        fs::read_to_string(&auth).unwrap(),
        "ssh-ed25519 first\nssh-ed25519 next\n"
    );
    assert_eq!(
        fs::read_to_string(&management).unwrap(),
        "existing management\nssh-ed25519 next\n"
    );
    for path in [&auth, &management] {
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
    }
    assert!(ssh.join("unrelated").is_symlink());
    assert!(enroll(b"ssh-ed25519 foo\ninjected").is_err());
    fs::set_permissions(&ssh, Permissions::from_mode(0o777)).unwrap();
    assert!(enroll(b"key").is_err());
}

#[test]
fn enrollment_rejects_symlinks_hardlinks_fifos_and_oversized_files() {
    let tmp = tempdir().unwrap();
    let dir = Directory::fixture(tmp.path());
    let uid = Uid::effective();
    let management = tmp.path().join("management-authorized-keys");
    let ssh = tmp.path().join(".ssh");
    let auth = ssh.join("authorized_keys");
    let victim = tmp.path().join("victim");
    fs::write(&victim, "untouched").unwrap();
    let enroll = || append_key(&dir, &dir, uid, b"new key");
    symlink(tmp.path(), &ssh).unwrap();
    assert!(enroll().is_err());
    fs::remove_file(&ssh).unwrap();
    fs::create_dir(&ssh).unwrap();
    for (path, other) in [(&management, &auth), (&auth, &management)] {
        fs::write(other, "existing").unwrap();
        for kind in ["symlink", "hardlink", "fifo", "oversized"] {
            match kind {
                "symlink" => symlink(&victim, path).unwrap(),
                "hardlink" => fs::hard_link(&victim, path).unwrap(),
                "fifo" => mkfifo(path, Mode::S_IRWXU).unwrap(),
                _ => File::create(path)
                    .unwrap()
                    .set_len(MAX_BYTES as u64 + 1)
                    .unwrap(),
            }
            assert!(enroll().is_err());
            assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
            assert_eq!(fs::read_to_string(other).unwrap(), "existing");
            fs::remove_file(path).unwrap();
        }
        fs::remove_file(other).unwrap();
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
    let install = || ssh_policy(tmp.path(), &dir, |_| true);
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
    let install = |ok| ssh_policy(tmp.path(), &dir, |_| ok);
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
    for old in [
        concat!(
            "Match User tako\n",
            "    AuthorizedKeysFile .ssh/authorized_keys /etc/ssh/tako-network/authorized_keys\n",
            "Match all\n",
        )
        .into(),
        POLICY.replace(
            "tako-network-helper --authorized-keys",
            "network-authorized-keys",
        ),
    ] {
        fs::write(&config, original).unwrap();
        fs::write(&policy, &old).unwrap();
        assert!(install(false).is_err());
        assert_eq!(fs::read_to_string(&config).unwrap(), original);
        assert_eq!(fs::read_to_string(&policy).unwrap(), old);
        install(true).unwrap();
        install(true).unwrap();
        assert_eq!(
            fs::read_to_string(&config).unwrap(),
            format!("Include {}\n{original}", policy.display())
        );
        assert_eq!(fs::read_to_string(&policy).unwrap(), POLICY);
    }
    let linked = tmp.path().join("linked");
    fs::hard_link(&config, &linked).unwrap();
    assert!(install(true).is_err());
    fs::remove_file(&config).unwrap();
    symlink(&linked, &config).unwrap();
    assert!(install(true).is_err());
    assert!(config.is_symlink());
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
    ssh_policy(tmp.path(), &dir, |path| {
        Command::new(sshd)
            .args(["-t", "-f"])
            .arg(path)
            .status()
            .unwrap()
            .success()
    })
    .unwrap();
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
            "/usr/local/libexec/tako/tako-network-helper --authorized-keys %u"
        } else {
            "none"
        };
        assert!(text.contains(&format!("authorizedkeyscommand {command}\n")));
        assert!(text.contains(&format!("authorizedkeysfile {file}\n")));
    }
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
