use super::*;
use std::time::SystemTime;

fn mapping() -> Mapping {
    Mapping {
        uid: "0 1000 1".into(),
        gid: "0 1000 1".into(),
    }
}

fn store(root: &Path) -> Store {
    Store::at(root.join("store"), mapping()).unwrap()
}

fn seed(root: &Path, command: &str) -> io::Result<String> {
    let config = serde_json::to_vec(&json!({
        "architecture":"amd64","os":"linux",
        "rootfs":{"type":"layers","diff_ids":[]},
        "config":{"Cmd":[command],"ExposedPorts":{"8080/tcp":{}}}
    }))?;
    let hex = sha(&config);
    let path = store(root).objects.join(&hex);
    fs::create_dir_all(path.join("rootfs"))?;
    write(&path.join("config.json"), &config)?;
    write(
        &path.join("record.json"),
        &serde_json::to_vec(&Record {
            version: 0,
            mapping: mapping(),
            allocated_bytes: 8192,
            source_digest: format!("sha256:{hex}"),
        })?,
    )?;
    File::open(&path)?.set_modified(SystemTime::UNIX_EPOCH)?;
    Ok(format!("sha256:{hex}"))
}

#[test]
fn aliases_are_immutable_and_collection_honors_pins_and_open_leases() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let id = seed(root, "first")?;
    let other = seed(root, "second")?;
    let alias = "localhost/tako-release:ref";
    store(root).alias(&id, alias)?;
    assert!(store(root).alias(&other, alias).is_err());
    File::open(store(root).alias_path(alias))?.set_modified(SystemTime::UNIX_EPOCH)?;
    store(root).collect(&[alias.to_owned()], None)?;
    let current = store(root).acquire(alias)?;
    assert_eq!(current.id, id);
    assert_eq!(
        current.inspect()["Config"]["ExposedPorts"]["8080/tcp"],
        json!({})
    );
    assert_eq!(current.inspect()["Size"], 8192);
    assert!(store(root).acquire(&other).is_err());
    store(root).collect(&[], None)?;
    assert!(current.rootfs.exists());
    assert!(store(root).collect(&[], Some(alias)).is_err());
    drop(current);
    assert!(
        store(root)
            .collect(std::slice::from_ref(&id), Some(alias))
            .is_err()
    );
    store(root).collect(&[], None)?;
    assert!(store(root).acquire(&id).is_err());
    assert!(!store(root).alias_path(alias).exists());
    Ok(())
}

#[test]
fn ignores_active_stage_and_counts_hard_links_once() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let active = store(root).stage()?;
    let abandoned = store(root).staging.join("incoming-crash");
    fs::create_dir(&abandoned)?;
    store(root).collect(&[], None)?;
    assert!(active.path().exists());
    assert!(!abandoned.exists());
    let file = active.path().join("a");
    fs::write(&file, vec![42; 16384])?;
    fs::hard_link(&file, active.path().join("b"))?;
    let expected = (active.path().metadata()?.blocks() + file.metadata()?.blocks()) * 512;
    assert_eq!(collect::allocated(active.path())?, expected);
    Ok(())
}

#[test]
fn docker_save_zstd_verifies_config_and_uses_the_original_diff_id() -> io::Result<()> {
    fn append(builder: &mut tar::Builder<File>, name: &str, bytes: &[u8]) -> io::Result<()> {
        let mut h = tar::Header::new_ustar();
        h.set_mode(0o644);
        h.set_uid(0);
        h.set_gid(0);
        h.set_size(bytes.len() as u64);
        builder.append_data(&mut h, name, bytes)
    }
    let mut layer = tar::Builder::new(tempfile::tempfile()?);
    append(&mut layer, "hello", b"hello")?;
    let mut reader = layer.into_inner()?;
    use std::io::Seek;
    reader.rewind()?;
    let mut raw = Vec::new();
    reader.read_to_end(&mut raw)?;
    let config = serde_json::to_vec(&json!({
        "os":"linux","architecture":if cfg!(target_arch="aarch64"){"arm64"}else{"amd64"},
        "rootfs":{"type":"layers","diff_ids":[format!("sha256:{}",sha(&raw))]}
    }))?;
    let mut tar = tar::Builder::new(tempfile::tempfile()?);
    append(
        &mut tar,
        "manifest.json",
        br#"[{"Config":"config.json","RepoTags":[],"Layers":["layers/0.tar"]}]"#,
    )?;
    append(&mut tar, "config.json", &config)?;
    append(&mut tar, "layers/0.tar", &zstd::encode_all(&raw[..], 3)?)?;
    let mut file = tar.into_inner()?;
    let dir = tempfile::tempdir()?;
    let layout = dir.path().join("input");
    file.rewind()?;
    assert!(archive::convert(file.try_clone()?, &layout, &"0".repeat(64)).is_err());
    file.rewind()?;
    let manifest = archive::convert(file, &layout, &sha(&config))?;
    let synthetic = dir.path().join("prepared");
    let admitted = admission::stage(&layout, &synthetic, &manifest, &mapping())?;
    assert_eq!(config, admitted);
    assert_eq!(
        fs::read(synthetic.join("blobs/sha256").join(sha(&raw)))?,
        raw
    );
    Ok(())
}

// Keep fixture construction inside the image module. Only this test can
// manufacture an Image without going through admission and verification.
#[tokio::test]
#[ignore = "requires a fresh, delegated rootless test anchor and the static Tako probe"]
async fn tako_run_lifecycle() {
    use crate::{data_dir, network::NetworkState, run_dir, spec, task::Task};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    use std::time::Duration;
    assert!(crate::task::use_tako_run().unwrap());
    let probe = std::env::var_os("TAKO_TEST_PROBE").unwrap();
    let id = "a".repeat(64);
    let bundle = run_dir().join("tasks").join(&id);
    let net_dir = run_dir().join("networks").join(&id);
    let lower = data_dir().join("fixture");
    assert!(
        !run_dir().exists() && !data_dir().exists(),
        "use an empty test home"
    );
    for path in [
        &bundle,
        &net_dir,
        &lower,
        &crate::volume_root(),
        &data_dir().join("writable"),
        &data_dir().join("logs"),
    ] {
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(path)
            .unwrap();
    }
    fs::write(run_dir().join("owner.pid"), std::process::id().to_string()).unwrap();
    let namespace = net_dir.join("netns");
    File::create_new(&namespace).unwrap();
    let owner = fs::read_link("/proc/self/ns/net").unwrap();
    let mut child = std::process::Command::new("readlink");
    child.arg("/proc/self/ns/net");
    crate::namespaces::attach_new_net(&mut child, &namespace).unwrap();
    let output = child.output().unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        owner.to_str().unwrap()
    );
    assert_eq!(fs::read_link("/proc/self/ns/net").unwrap(), owner);
    assert_ne!(
        fs::metadata(&namespace).unwrap().ino(),
        fs::metadata("/proc/self/ns/net").unwrap().ino()
    );
    fs::write(
        net_dir.join("ready"),
        fs::metadata(&namespace).unwrap().ino().to_string(),
    )
    .unwrap();
    crate::task::preflight().await.unwrap();
    let network = NetworkState {
        namespace,
        ports: vec![],
        resolv_conf: "nameserver 127.0.0.1".into(),
        hosts: "127.0.0.1 localhost".into(),
        ip: std::net::Ipv4Addr::LOCALHOST,
    };
    fs::copy(probe, lower.join("probe")).unwrap();
    let image = Image {
        id: "fixture".into(),
        rootfs: lower.clone(),
        config: json!({"Cmd":["probe","managed"],"Env":["PATH=/"]}),
        manifest: json!({}),
        source_digest: String::new(),
        allocated_bytes: 0,
        _lease: Arc::new(File::open(lower).unwrap()),
    };
    use crate::service::{Limits, Mount, Secret, Service};
    let mut service = Service::new("fixture", Some("fixture"));
    service.hostname = Some("managed".into());
    service
        .labels
        .push(("sh.tako.compose.project".into(), "app".into()));
    service.mounts = vec![
        Mount::Volume {
            source: "app_cache".into(),
            target: "/cache".into(),
            read_only: false,
            nocopy: false,
        },
        Mount::Tmpfs {
            target: "/run".into(),
            size: Some("1m".into()),
            mode: Some(0o755),
            noexec: true,
            read_only: false,
            uid: None,
            gid: None,
        },
    ];
    service.secrets.push(Secret {
        target: "/run/tako-bootstrap.json".into(),
        value: "token".into(),
        uid: 0,
        gid: 0,
        mode: 0o400,
    });
    service.limits = Limits {
        memory: Some("128m".into()),
        swap: Some("128m".into()),
        memory_reservation: Some("1m".into()),
        cpus: Some("1".into()),
        pids: Some("32".into()),
        nofile: Some(1024),
        ..Default::default()
    };
    service.read_only = true;
    let spec = spec::Spec::try_from(service).unwrap();
    spec::prepare(&spec, &id, &bundle, &image, &network).unwrap();
    let task = Task::new(bundle.clone(), id.clone(), false, None).unwrap();
    let data = crate::volume_root().join("app_cache/_data");
    // Reject a stale namespace receipt, then fail publication after clone.
    // Neither failed attempt may enter application code or block a retry.
    let ready = net_dir.join("ready");
    let inode = fs::read(&ready).unwrap();
    fs::write(&ready, "0").unwrap();
    assert!(task.start().await.is_err());
    fs::write(&ready, inode).unwrap();
    task.remove().await.unwrap();
    let broker = crate::task::interrupt_publication().await.unwrap();
    let failure = task.start().await.unwrap_err();
    assert!(failure.contains("lost tako-run handoff"), "{failure}");
    assert_eq!(fs::metadata(bundle.join(".init")).unwrap().len(), 0);
    assert!(!bundle.join("init").exists());
    assert_eq!(
        rustix::process::waitpgid(broker, rustix::process::WaitOptions::NOHANG).unwrap_err(),
        rustix::io::Errno::CHILD
    );
    assert!(!task.adopt().await.unwrap().running);
    task.remove().await.unwrap();
    fs::write(bundle.join(".init"), "interrupted").unwrap();
    assert!(task.start().await.is_err());
    task.remove().await.unwrap();
    assert!(!data.join("visits").exists());
    let guard = File::open(&bundle).unwrap();
    guard.try_lock().unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        drop(guard);
    });
    for iteration in 1..=2 {
        let pid = task.start().await.unwrap().pid;
        assert_eq!(task.start().await.unwrap().pid, pid);
        let limit = task
            .exec(&["probe".into(), "managed-limit".into()])
            .await
            .unwrap();
        assert!(limit.status.success(), "{limit:?}");
        let health = task
            .exec_input(
                &["probe".into(), "managed-health".into()],
                b"input".to_vec(),
            )
            .await
            .unwrap();
        assert!(health.status.success(), "{:?}", health);
        assert_eq!(health.stdout, b"ok\n");
        assert!(
            task.probe(
                &["probe".into(), "managed-tree".into()],
                Duration::from_millis(300)
            )
            .await
            .is_err()
        );
        assert_eq!(fs::read_to_string(data.join("child")).unwrap(), "started");
        fs::remove_file(data.join("child")).unwrap();
        let membership = fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
        let group =
            Path::new("/sys/fs/cgroup").join(membership.trim().strip_prefix("0::/").unwrap());
        assert!(!group.join("exec").exists());
        assert_eq!(
            fs::read_to_string(group.join("cgroup.procs"))
                .unwrap()
                .trim(),
            pid.to_string()
        );
        assert!(task.inspect().running);
        fs::write(data.join("stop"), "").unwrap();
        let status = tokio::time::timeout(Duration::from_secs(5), task.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status, 42);
        fs::remove_file(data.join("stop")).unwrap();
        assert_eq!(
            fs::read_to_string(data.join("visits")).unwrap().len(),
            iteration
        );
    }
    task.remove().await.unwrap();

    release.join().unwrap();
    // A short-lived PID 1 can exit before the launcher replies. Exercise
    // the production broker, status collection and deletion on every cycle.
    if let Ok(count) = std::env::var("TAKO_TEST_CYCLES") {
        let count = count.parse::<usize>().unwrap();
        assert!(count > 0);
        fs::write(data.join("stop"), "").unwrap();
        let descriptors = || fs::read_dir("/proc/self/fd").unwrap().count();
        let initial = descriptors();
        let start = std::time::Instant::now();
        let mut elapsed = Vec::with_capacity(count);
        for n in 1..=count {
            let before = std::time::Instant::now();
            task.start().await.unwrap();
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), task.wait())
                    .await
                    .unwrap()
                    .unwrap(),
                42
            );
            task.remove().await.unwrap();
            elapsed.push(before.elapsed().as_micros());
            if n % 10000 == 0 || n == count {
                assert_eq!(
                    fs::metadata(data.join("visits")).unwrap().len(),
                    n as u64 + 2
                );
                assert!(!bundle.join("states").join(&id).exists());
                assert!(!bundle.join("init").exists());
                assert!(descriptors() <= initial);
                eprintln!(
                    "{n} cycles in {:?}, {} descriptors",
                    start.elapsed(),
                    descriptors()
                );
            }
        }
        elapsed.sort_unstable();
        for q in [500, 950, 990, 999] {
            eprintln!(
                "p{} = {} us per cycle",
                q as f64 / 10.,
                elapsed[(count * q).div_ceil(1000) - 1]
            );
        }
    }
    spec::cleanup(&bundle).unwrap();
    rustix::mount::unmount(&network.namespace, rustix::mount::UnmountFlags::empty()).unwrap();
    assert!(!bundle.join("states").join(id).exists());
}
