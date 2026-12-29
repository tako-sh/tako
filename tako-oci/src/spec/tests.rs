use super::*;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
};

use crate::service::{self, Service};

fn request() -> Service {
    Service::new("sha256:1", Some("app"))
}

#[test]
fn service_boundaries_and_limits() {
    let mut app = request();
    app.labels.push((
        "sh.tako.network".into(),
        "00112233445566778899aabbccddeeff".into(),
    ));
    app.networks
        .push(service::Network::named("tako-app-abc123".into()));
    app.networks
        .push(service::Network::named("tako-svc-001122334455".into()));
    app.dns.push("10.64.1.1".into());
    app.ports.push(service::PublishedPort {
        host: None,
        target: 80,
    });
    app.mounts.push(
        service::Mount::bind("/opt/tako/apps/app/prod/data/app", "/tako/data", false).unwrap(),
    );
    app.user = Some("1000:1001".into());
    app.umask = Some(7);
    app.limits = service::Limits {
        cpus: Some("2".into()),
        memory: Some("2g".into()),
        swap: Some("2g".into()),
        pids: Some("512".into()),
        nofile: Some(4096),
        ..Default::default()
    };
    app.secrets.push(service::Secret {
        target: "/run/tako-bootstrap.json".into(),
        value: "secret-data".into(),
        uid: 0,
        gid: 0,
        mode: 0o444,
    });
    app.env.push(("TOKEN".into(), "secret-env".into()));
    assert!(!format!("{app:?}").contains("secret"));
    let spec = Spec::try_from(app).unwrap();
    assert_eq!(spec.option("group-add"), Some("keep-groups"));
    assert!(!format!("{spec:?}").contains("secret"));
    let mut record = json!(spec);
    assert_eq!(record["secrets"][0]["name"], "resource0");
    // Records written before typed requests counted environment entries too.
    record["secrets"][0]["name"] = json!("resource42");
    let spec: Spec = serde_json::from_value(record).unwrap();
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
    let mut app = request();
    app.labels
        .push(("sh.tako.compose.project".into(), "tako-project".into()));
    app.networks.push(service::Network {
        name: "tako-project_private".into(),
        aliases: vec!["database".into(), "db".into()],
        internal: true,
        ipv6: true,
    });
    app.mounts.push(service::Mount::Volume {
        source: "tako-project_data".into(),
        target: "/var/lib/db".into(),
        read_only: true,
        nocopy: true,
    });
    app.mounts.push(service::Mount::Tmpfs {
        target: "/tmp".into(),
        read_only: false,
        noexec: false,
        uid: None,
        gid: None,
        size: Some("16m".into()),
        mode: Some(0o1777),
    });
    app.cap_drop.push("ALL".into());
    app.env.push(("TOKEN".into(), "override".into()));
    app.program.entrypoint = Some(vec!["/worker".into()]);
    let spec = Spec::try_from(app).unwrap();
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
    let mut app = request();
    app.user = Some("app:staff".into());
    let mut override_spec = Spec::try_from(app).unwrap();
    override_spec.command = vec!["hello".into()];
    let p = process::process(&override_spec, image.path(), &cfg, "test").unwrap();
    assert_eq!(p["user"], json!({"uid":123,"gid":789}));
    assert_eq!(p["args"], json!(["entrypoint", "hello"]));
}

#[test]
fn malformed_or_untrusted_options_are_rejected() {
    for key in [
        "privileged",
        "security_opt",
        "userns",
        "cap_add",
        "keep_groups",
        "native_id",
    ] {
        let mut value = json!(request());
        value[key] = json!(true);
        assert!(serde_json::from_value::<Service>(value).is_err(), "{key}");
    }
    let reject = |change: fn(&mut Service)| {
        let mut app = request();
        change(&mut app);
        assert!(Spec::try_from(app).is_err());
    };
    reject(|s| s.limits.memory = Some("18446744073709551615g".into()));
    reject(|s| s.limits.shm_size = Some("512oops".into()));
    reject(|s| s.limits.oom_score_adj = Some("1001".into()));
    reject(|s| s.log_bytes = Some(u64::MAX));
    reject(|s| s.workdir = Some("relative".into()));
    reject(|s| s.stop_signal = Some("SIGUNKNOWN".into()));
    reject(|s| s.limits.cpus = Some("NaN".into()));
    reject(|s| s.cap_drop.push("SETUUD".into()));
    reject(|s| {
        s.networks
            .push(service::Network::named("tako-svc-001122334455".into()))
    });
    reject(|s| {
        s.ports.push(service::PublishedPort {
            host: Some(0),
            target: 80,
        })
    });
    reject(|s| {
        s.ports.push(service::PublishedPort {
            host: None,
            target: 0,
        })
    });
    reject(|s| s.env = vec![("A".into(), "1".into()), ("A".into(), "2".into())]);
    reject(|s| s.labels.push(("sh.tako.managed".into(), "true".into())));
    reject(|s| {
        s.secrets.push(service::Secret {
            target: "/token".into(),
            uid: u32::MAX,
            gid: 0,
            mode: 0o444,
            value: "sensitive".into(),
        })
    });
    reject(|s| s.program.command.push("bad\0value".into()));
    for target in ["/proc", "/data/../etc", "/data/logs", "/data", "/etc/hosts"] {
        let mut app = request();
        app.mounts
            .push(service::Mount::bind("/opt/tako/shared/data/app", "/data", false).unwrap());
        app.mounts.push(service::Mount::Tmpfs {
            target: target.into(),
            read_only: false,
            noexec: false,
            uid: None,
            gid: None,
            size: None,
            mode: None,
        });
        assert!(Spec::try_from(app).is_err(), "{target}");
    }
    for source in ["../shared", "theirs_db", "mine_../outside"] {
        let mut app = request();
        app.labels
            .push(("sh.tako.compose.project".into(), "mine".into()));
        app.mounts.push(service::Mount::Volume {
            source: source.into(),
            target: "/data".into(),
            read_only: false,
            nocopy: false,
        });
        assert!(Spec::try_from(app).is_err(), "{source}");
    }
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
    let mut app = request();
    app.cap_drop.push("CAP_CHOWN".into());
    let spec = Spec::try_from(app).unwrap();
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
    use service::Installation::{Install, Prepared};
    let key = "a".repeat(64);
    let mut installer = request();
    installer.installation = Some(Install { cache: key.clone() });
    assert!(Spec::try_from(installer.clone()).is_err());
    installer.job = true;
    assert_eq!(
        Spec::try_from(installer.clone())
            .unwrap()
            .option("tako-install-cache"),
        Some(key.as_str())
    );
    let mut app = request();
    app.installation = Some(Prepared { key: key.clone() });
    assert_eq!(
        Spec::try_from(app).unwrap().option("tako-prepared"),
        Some(key.as_str())
    );
    for invalid in [
        Install {
            cache: "../other".into(),
        },
        Prepared {
            key: "deadbeef".into(),
        },
        Prepared {
            key: key.to_uppercase(),
        },
    ] {
        let mut bad = installer.clone();
        bad.installation = Some(invalid);
        assert!(Spec::try_from(bad).is_err());
    }
    let mut mounted = installer.clone();
    mounted.mounts.push(
        service::Mount::bind("/opt/tako/apps/app/prod/data/app", "/tako/data", false).unwrap(),
    );
    assert!(Spec::try_from(mounted).is_err());
    let mut published = installer.clone();
    published.ports.push(service::PublishedPort {
        host: None,
        target: 80,
    });
    assert!(Spec::try_from(published).is_err());
    let mut connected = installer.clone();
    connected
        .networks
        .push(service::Network::named("private".into()));
    assert!(Spec::try_from(connected).is_err());
    installer.secrets.push(service::Secret {
        target: "/key".into(),
        value: "secret".into(),
        uid: 0,
        gid: 0,
        mode: 0o400,
    });
    assert!(Spec::try_from(installer).is_err());
}

#[test]
fn mount_and_port_counts_are_bounded() {
    use super::parse::{MAX_MOUNTS, MAX_PORTS};
    let tmpfs = |target: String| service::Mount::Tmpfs {
        target,
        read_only: false,
        noexec: false,
        uid: None,
        gid: None,
        size: None,
        mode: None,
    };
    let mut app = request();
    for index in 0..MAX_MOUNTS {
        app.mounts.push(tmpfs(format!("/m{index}")));
    }
    assert!(Spec::try_from(app).is_ok());

    let mut oversized = request();
    for index in 0..=MAX_MOUNTS {
        oversized.mounts.push(tmpfs(format!("/m{index}")));
    }
    assert!(Spec::try_from(oversized).is_err());

    let mut combined = request();
    for index in 0..MAX_MOUNTS {
        combined.mounts.push(tmpfs(format!("/m{index}")));
    }
    combined.secrets.push(service::Secret {
        target: "/run/secret".into(),
        value: "secret".into(),
        uid: 0,
        gid: 0,
        mode: 0o400,
    });
    assert!(Spec::try_from(combined).is_err());

    let mut ports = request();
    for target in 1..=MAX_PORTS as u16 {
        ports
            .ports
            .push(service::PublishedPort { host: None, target });
    }
    assert!(Spec::try_from(ports).is_ok());
    let mut oversized = request();
    for target in 1..=MAX_PORTS as u16 {
        oversized
            .ports
            .push(service::PublishedPort { host: None, target });
    }
    oversized.ports.push(service::PublishedPort {
        host: None,
        target: MAX_PORTS as u16 + 1,
    });
    assert!(Spec::try_from(oversized).is_err());

    let mut duplicate_host = request();
    for _ in 0..2 {
        duplicate_host.ports.push(service::PublishedPort {
            host: Some(8080),
            target: 80,
        });
    }
    assert!(Spec::try_from(duplicate_host).is_err());
}

#[test]
fn mount_target_overlap_respects_component_boundaries() {
    let bind =
        |target: &str| service::Mount::bind("/opt/tako/shared/data/app", target, false).unwrap();
    let tmpfs = |target: &str| service::Mount::Tmpfs {
        target: target.into(),
        read_only: false,
        noexec: false,
        uid: None,
        gid: None,
        size: None,
        mode: None,
    };
    let mut cases = vec![
        (vec![bind("/data"), bind("/database")], true),
        (vec![bind("/data"), bind("/data/sub")], false),
        (vec![bind("/data/sub"), bind("/data")], false),
        (vec![tmpfs("/data"), bind("/data/sub")], true),
        (vec![bind("/data/sub"), tmpfs("/data")], true),
        (vec![tmpfs("/data"), tmpfs("/data/sub")], true),
        (vec![bind("/data"), bind("/data")], false),
        (
            vec![tmpfs("/data"), bind("/data/sub"), tmpfs("/data/sub/nested")],
            false,
        ),
    ];
    for (mounts, allowed) in cases.drain(..) {
        let mut app = request();
        app.mounts = mounts;
        assert_eq!(Spec::try_from(app).is_ok(), allowed);
    }
}

#[test]
fn projects_cannot_request_peer_listeners() {
    let mut service = request();
    service.peer_address = Some("fd00::ab".parse().unwrap());
    service.ports.push(service::PublishedPort {
        host: Some(9852),
        target: 9852,
    });
    assert!(Spec::try_from(service.clone()).is_err());
    service.labels.extend([
        ("sh.tako.kind".into(), "system".into()),
        ("sh.tako.service".into(), "broker".into()),
    ]);
    assert!(Spec::try_from(service.clone()).is_ok());
    for (role, host, target) in [
        ("etcd", 9854, 2379),
        ("etcd", 9855, 2380),
        ("postgres", 9856, 5432),
        ("postgres", 9857, 8008),
    ] {
        service.ports[0] = service::PublishedPort {
            host: Some(host),
            target,
        };
        service.labels.last_mut().unwrap().1 = "broker".into();
        assert!(Spec::try_from(service.clone()).is_err());
        service.labels.last_mut().unwrap().1 = role.into();
        assert!(Spec::try_from(service.clone()).is_ok());
        service.ports[0].target = 8080;
        assert!(Spec::try_from(service.clone()).is_err());
    }
}

#[test]
fn image_worker_does_not_inherit_host_groups() {
    let mut worker = request();
    worker.network_disabled = true;
    worker.mounts.push(
        service::Mount::bind(
            "/opt/tako/runtime/images/worker-7aZ289",
            "/run/tako-images",
            true,
        )
        .unwrap(),
    );
    let spec = Spec::try_from(worker).unwrap();
    assert_eq!(spec.option("group-add"), None);
}
