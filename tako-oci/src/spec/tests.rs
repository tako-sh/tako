use super::*;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
};

fn request(flags: &[&str], env: &[(&str, &str)]) -> Result<Spec, String> {
    let args = ["--name=app", "--label=sh.tako.managed=true"]
        .iter()
        .chain(flags)
        .chain(&["--", "sha256:1"])
        .map(|v| v.to_string())
        .collect::<Vec<_>>();
    let env = env
        .iter()
        .map(|&(k, v)| (k.to_owned(), v.to_owned()))
        .collect::<Vec<_>>();
    parse(&args, &env)
}

#[test]
fn service_boundaries_and_limits() {
    let spec = request(
        &[
            "--pull=never",
            "--image-volume=ignore",
            "--http-proxy=false",
            "--security-opt=no-new-privileges",
            "--label=sh.tako.kind=http",
            "--network=tako-app-abc123",
            "--label=sh.tako.network=00112233445566778899aabbccddeeff",
            "--network=tako-svc-001122334455",
            "--dns=10.64.1.1",
            "--publish=127.0.0.1::80/tcp",
            "--mount=type=bind,source=/opt/tako/apps/app/prod/data/app,target=/tako/data",
            "--group-add=keep-groups",
            "--user=1000:1001",
            "--umask=0007",
            "--cpus=2",
            "--memory=2g",
            "--memory-swap=2g",
            "--pids-limit=512",
            "--ulimit=nofile=4096:4096",
            "--log-driver=k8s-file",
            "--log-opt=max-size=10485760",
            "--secret=resource0,type=mount,target=/run/tako-bootstrap.json,mode=0444",
        ],
        &[
            ("TOKEN", "secret-env"),
            ("__TAKO_OCI_SECRET_resource0", "secret-data"),
        ],
    )
    .unwrap();
    assert!(!format!("{spec:?}").contains("secret"));
    assert_eq!(spec.secrets[0].value, "secret-data");
    assert_eq!(spec.env.len(), 1);
    assert_eq!(spec.network.ports[0].host, 0);
    assert_eq!(spec.network.ports[0].target, 80);
    assert!(spec.network.networks[1].internal);
    assert!(spec.network.networks[1].native_id.is_some());
    assert_eq!(
        limits::resources(&spec).unwrap(),
        json!({
            "cpu":{"period":100000,"quota":200000},
            "memory":{"limit":2147483648_u64,"swap":2147483648_u64},"pids":{"limit":512}
        })
    );
    let image = tempfile::tempdir().unwrap();
    let process = process::process(&spec, image.path(), &json!({"Cmd":["/app"]}), "app").unwrap();
    assert_eq!(process["user"], json!({"uid":1000,"gid":1001,"umask":7}));
    assert_eq!(process["capabilities"]["effective"], json!([]));
    assert_eq!(process["rlimits"][0]["hard"], 4096);
    assert_eq!(process["noNewPrivileges"], true);
    assert!(!process.to_string().contains("secret-data"));
}

#[test]
fn compose_uses_explicit_entrypoint_and_image_account() {
    let spec = request(
        &[
            "--hostname=test",
            "--label=sh.tako.compose.project=tako-project",
            "--network=tako-project_private:alias=database,alias=db,internal=true,ipv6=true",
            "--mount=type=volume,source=tako-project_data,target=/var/lib/db,ro,volume-nocopy",
            "--tmpfs=/tmp:rw,nosuid,size=16m,mode=1777",
            "--cap-drop=ALL",
            "--health-cmd=true",
            "--restart=on-failure",
            r#"--entrypoint=["/worker"]"#,
        ],
        &[("TOKEN", "override")],
    )
    .unwrap();
    assert!(spec.mounts[0].read_only && spec.mounts[0].nocopy);
    assert!(spec.mounts[1].tmpfs.contains(&"size=16777216".into()));
    assert_eq!(spec.network.networks[0].aliases, ["database", "db"]);
    assert!(spec.network.networks[0].dns && spec.network.networks[0].ipv6);
    let image = tempfile::tempdir().unwrap();
    let etc = image.path().join("etc");
    fs::create_dir(&etc).unwrap();
    fs::write(etc.join("passwd"), "app:x:123:456::/home/app:/bin/sh\n").unwrap();
    fs::write(etc.join("group"), "staff:x:789:app\n").unwrap();
    let cfg = json!({"User":"app","Cmd":["server"],"Entrypoint":["entrypoint"],
        "WorkingDir":"/app","Env":["FOO=one=two","TOKEN=old"]});
    let p = process::process(&spec, image.path(), &cfg, "test").unwrap();
    assert_eq!(p["args"], json!(["/worker"]));
    assert_eq!(p["cwd"], "/app");
    assert_eq!(
        p["user"],
        json!({"uid":123,"gid":456,"additionalGids":[789]})
    );
    let env = p["env"].as_array().unwrap();
    assert!(env.contains(&json!("TOKEN=override")));
    assert!(env.contains(&json!("FOO=one=two")));
    assert!(env.contains(&json!("HOME=/home/app")));
    assert!(!env.contains(&json!("TOKEN=old")));
    let mut override_spec = request(&["--user=app:staff"], &[]).unwrap();
    override_spec.command = vec!["hello".into()];
    let p = process::process(&override_spec, image.path(), &cfg, "test").unwrap();
    assert_eq!(p["user"], json!({"uid":123,"gid":789}));
    assert_eq!(p["args"], json!(["entrypoint", "hello"]));
}

#[test]
fn malformed_or_untrusted_options_are_rejected() {
    for flag in [
        "--privileged",
        "--security-opt=seccomp=unconfined",
        "--userns=host",
        "--mount=type=volume,source=../shared,target=/var/db",
        "--tmpfs=/proc",
        "--mount=type=tmpfs,target=/data/../etc",
        "--tmpfs=/tmp:bind",
        "--secret=unknown,type=mount,target=/token",
        "--publish=0.0.0.0:123:80/tcp",
        "--memory=18446744073709551615g",
        "--cpus=NaN",
        "--cap-add=SYS_ADMIN",
        "--cap-drop=SETUUD",
        "--group-add=keep-groups",
        "--mount=type=volume,source=another_project,target=/data",
        "--network=tako-svc-001122334455",
    ] {
        assert!(request(&[flag], &[]).is_err(), "{flag}")
    }
    assert!(
        request(
            &[
                "--mount=type=bind,source=/opt/tako/shared/data/app,target=/data",
                "--tmpfs=/data/logs"
            ],
            &[]
        )
        .is_err()
    );
    assert!(request(&[], &[("__TAKO_OCI_SECRET_extra", "text")]).is_err());
    assert!(
        request(
            &[
                "--label=sh.tako.compose.project=mine",
                "--mount=type=volume,source=theirs_db,target=/data"
            ],
            &[]
        )
        .is_err()
    );
    assert!(
        request(
            &["--secret=foo,type=mount,target=/token,uid=4294967295"],
            &[("__TAKO_OCI_SECRET_foo", "sensitive")]
        )
        .is_err()
    );
}

#[test]
fn managed_binds_do_not_follow_host_symlinks() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("apps/app/prod/data/app");
    fs::create_dir_all(&path).unwrap();
    let mut bind = Mount {
        target: "/data".into(),
        source: path.display().to_string(),
        ..Default::default()
    };
    assert_eq!(files::managed(root.path(), &bind).unwrap(), path);
    fs::remove_dir(&path).unwrap();
    symlink(root.path(), &path).unwrap();
    assert!(files::managed(root.path(), &bind).is_err());
    bind.source = root
        .path()
        .join("apps/app/prod/data/tako")
        .display()
        .to_string();
    assert!(files::managed(root.path(), &bind).is_err());
}

#[test]
fn volume_initialized_once_without_following_links() {
    let images = tempfile::tempdir().unwrap();
    let db = images.path().join("db");
    fs::create_dir(&db).unwrap();
    fs::write(db.join("seed"), "original").unwrap();
    symlink("/etc/passwd", db.join("passwd")).unwrap();
    let root = tempfile::tempdir().unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let mut mount = Mount {
        kind: "volume".into(),
        source: "project_db".into(),
        target: "/db".into(),
        ..Default::default()
    };
    let create = |m: &Mount| files::volume(root.path(), images.path(), m).unwrap();
    let data = create(&mount);
    assert_eq!(fs::read_to_string(data.join("seed")).unwrap(), "original");
    assert_eq!(
        fs::read_link(data.join("passwd")).unwrap(),
        Path::new("/etc/passwd")
    );
    fs::write(data.join("seed"), "modified").unwrap();
    assert_eq!(
        fs::read_to_string(create(&mount).join("seed")).unwrap(),
        "modified"
    );
    mount.nocopy = true;
    mount.source = "project_empty".into();
    assert!(create(&mount).read_dir().unwrap().next().is_none());
}

#[test]
fn syscalls_and_capabilities_fail_closed() {
    let profile = seccomp::profile();
    assert_eq!(profile["defaultAction"], "SCMP_ACT_ERRNO");
    let allowed = profile["syscalls"][0]["names"].as_array().unwrap();
    for blocked in [
        "mount",
        "unshare",
        "setns",
        "bpf",
        "ptrace",
        "io_uring_setup",
        "clone",
        "clone3",
        "socket",
        "socketpair",
        "mknod",
        "mknodat",
    ] {
        assert!(!allowed.contains(&json!(blocked)))
    }
    assert_eq!(profile["syscalls"][1]["errnoRet"], libc::ENOSYS);
    let image = tempfile::tempdir().unwrap();
    let spec = request(&["--cap-drop=CAP_CHOWN"], &[]).unwrap();
    let p = process::process(&spec, image.path(), &json!({"Cmd":["/app"]}), "test").unwrap();
    let caps = p["capabilities"]["bounding"].as_array().unwrap();
    assert!(caps.contains(&json!("CAP_SETUID")));
    assert!(!caps.contains(&json!("CAP_SYS_ADMIN")));
    assert!(!caps.contains(&json!("CAP_CHOWN")));
}

#[test]
fn secret_files_never_overwrite_an_existing_path() {
    let bundle = tempfile::tempdir().unwrap();
    let write = |name| {
        files::write(
            bundle.path(),
            name,
            b"private",
            rustix::process::geteuid().as_raw(),
            rustix::process::getegid().as_raw(),
            0o440,
        )
    };
    let original = write("secret-0").unwrap();
    assert_eq!(
        fs::metadata(&original).unwrap().permissions().mode() & 0o777,
        0o440
    );
    assert!(write("secret-0").is_err());
    symlink(&original, bundle.path().join("secret-1")).unwrap();
    assert!(write("secret-1").is_err());
    assert_eq!(fs::read(original).unwrap(), b"private");
}

#[test]
fn installer_requires_a_private_cache_and_no_data_mounts() {
    let key = "a".repeat(64);
    let cache = format!("--tako-install-cache={key}");
    let prepared = format!("--tako-prepared={key}");
    assert!(request(&[&cache], &[]).is_ok());
    for flag in [
        "--tako-install-cache=../other",
        "--tako-prepared=deadbeef",
        &format!("--tako-prepared={}", key.to_uppercase()),
    ] {
        assert!(request(&[flag], &[]).is_err(), "{flag}");
    }
    for incompatible in [
        "--mount=type=bind,source=/opt/tako/apps/app/prod/data/app,target=/tako/data",
        "--publish=127.0.0.1::80/tcp",
        &prepared,
    ] {
        assert!(request(&[&cache, incompatible], &[]).is_err());
    }
    assert!(
        request(
            &[&cache, "--secret=key,type=mount,target=/key"],
            &[("__TAKO_OCI_SECRET_key", "secret")]
        )
        .is_err()
    );
}
