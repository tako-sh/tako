use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs as unix_fs;
use std::path::Path;

use serde_json::Value;
use tako_builder::{
    BuildOptions, Platform, build, export_docker_archive, export_oci_layout, export_tako_bundle,
};

fn options(context: &Path, store: &Path) -> BuildOptions {
    let mut opts = BuildOptions::new(context);
    opts.platform = Platform::parse("linux/arm64").unwrap();
    opts.store = Some(store.to_path_buf());
    opts
}

fn read_bundle(
    path: &Path,
) -> (
    Value,
    BTreeMap<String, Vec<u8>>,
    Vec<(String, u32, u64, u64, String, Option<String>)>,
) {
    let mut archive = tar::Archive::new(File::open(path).unwrap());
    let mut files = BTreeMap::new();
    let mut contents = BTreeMap::new();
    let mut layer_entries = Vec::new();
    let mut manifest = None;
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let name = entry.path().unwrap().to_string_lossy().into_owned();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        if name == "manifest.json" {
            manifest = Some(serde_json::from_slice::<Value>(&bytes).unwrap());
        }
        if name == "config.json" {
            files.insert(name.clone(), bytes.clone());
        }
        if name.starts_with("layers/") {
            files.insert(name.clone(), bytes.clone());
            let decoder = zstd::stream::read::Decoder::new(&bytes[..]).unwrap();
            let mut layer = tar::Archive::new(decoder);
            for item in layer.entries().unwrap() {
                let item = item.unwrap();
                let path = item.path().unwrap().to_string_lossy().into_owned();
                let header = item.header().clone();
                let mut data = Vec::new();
                if item.size() > 0 {
                    item.take(1024 * 1024).read_to_end(&mut data).unwrap();
                }
                let link = header
                    .link_name()
                    .ok()
                    .flatten()
                    .map(|l| l.to_string_lossy().into_owned());
                layer_entries.push((
                    path.clone(),
                    header.mode().unwrap_or(0),
                    header.uid().unwrap_or(0),
                    header.gid().unwrap_or(0),
                    link.unwrap_or_default(),
                    Some(String::from_utf8_lossy(&data).into_owned()),
                ));
                contents.insert(path, data);
            }
        }
    }
    let manifest = manifest.expect("manifest.json in bundle");
    assert!(manifest.is_array());
    assert_eq!(manifest[0]["Config"], "config.json");
    assert_eq!(manifest[0]["RepoTags"], serde_json::json!([]));
    (manifest, files, layer_entries)
}

#[test]
fn helper_preserves_feature_errors_and_honors_trace_setting() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    fs::create_dir_all(&context).unwrap();
    let request = dir.path().join("request.json");
    let store = dir.path().join("store");
    let opts = options(&context, &store);
    // Keep the parent's lease alive across helper invocations.
    fs::create_dir_all(store.join("leases")).unwrap();
    let lease = File::create(store.join("leases/parent")).unwrap();
    lease.lock_shared().unwrap();
    fs::write(&request, serde_json::to_vec(&(opts, "parent")).unwrap()).unwrap();

    for (instruction, trace, unsupported) in [
        ("COPY --link marker /marker", "0", true),
        ("RUN --mount=type=ssh true", "0", true),
        ("ONBUILD FROM scratch", "1", false),
        ("RUN --network=typo true", "1", false),
        ("TYPO abc", "1", false),
        (r#"RUN ["unsupported COPY flag"]"#, "1", false),
    ] {
        fs::write(
            context.join("Dockerfile"),
            format!("FROM scratch\n{instruction}\n"),
        )
        .unwrap();
        let response = dir.path().join(format!("response-{trace}.json"));
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_tako-builder"))
            .arg("__tako-builder-helper")
            .arg(&request)
            .arg(&response)
            .env("TAKO_BUILDER_TRACE", trace)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.contains("[trace]"), trace == "1", "{stderr}");
        let result: tako_builder::Result<tako_builder::BuiltImage> =
            serde_json::from_slice(&fs::read(response).unwrap()).unwrap();
        let error = result.unwrap_err();
        assert_eq!(error.is_unsupported(), unsupported, "{error}");
        assert!(
            error.to_string().starts_with("Dockerfile line 2:"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn scratch_multistage_copy_semantics_and_bundle_layout() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(context.join("dir")).unwrap();
    fs::write(context.join("a.txt"), b"alpha").unwrap();
    fs::write(context.join("dir/b.txt"), b"beta").unwrap();
    fs::write(context.join("ignored.txt"), b"secret").unwrap();
    fs::write(context.join(".dockerignore"), b"ignored.txt\n").unwrap();
    unix_fs::symlink("a.txt", context.join("link")).unwrap();
    fs::write(
        context.join("Dockerfile"),
        r#"FROM scratch AS build
ENV A=1
ARG WHO=world
WORKDIR /work
COPY --chmod=0755 a.txt ./dir/ ./
COPY --chown=1234:5678 link /links/
LABEL who=$WHO
FROM build AS final
COPY --from=build --chown=42:43 /work/ /app/
WORKDIR /app
ENV B="$A-two"
EXPOSE 8080
VOLUME /data
CMD ["/app/a.txt"]
"#,
    )
    .unwrap();
    let mut opts = options(&context, &store);
    opts.build_args.insert("WHO".into(), "tako".into());
    let image = build(opts).await.unwrap();
    let config: Value = serde_json::from_slice(&image.config_bytes).unwrap();
    assert_eq!(config["architecture"], "arm64");
    assert_eq!(config["os"], "linux");
    assert_eq!(config["config"]["WorkingDir"], "/app");
    assert_eq!(config["config"]["Labels"]["who"], "tako");
    assert_eq!(config["config"]["Cmd"], serde_json::json!(["/app/a.txt"]));
    assert_eq!(config["config"]["Volume"], Value::Null);
    assert_eq!(config["config"]["Volumes"]["/data"], serde_json::json!({}));
    assert_eq!(
        config["config"]["ExposedPorts"]["8080/tcp"],
        serde_json::json!({})
    );
    let env = config["config"]["Env"].as_array().unwrap();
    assert!(env.iter().any(|v| v == "A=1"));
    assert!(env.iter().any(|v| v == "B=1-two"));
    let diff_ids = config["rootfs"]["diff_ids"].as_array().unwrap();
    assert_eq!(diff_ids.len(), image.layers.len());
    assert_eq!(diff_ids.len(), 4);
    assert_eq!(image.layers.len(), 4);
    // Ownership and mode overrides survive COPY --chown/--chmod.
    let bundle_dir = dir.path().join("staging");
    let bundle = export_tako_bundle(&image, &bundle_dir).unwrap();
    let (_, files, entries) = read_bundle(&bundle);
    assert!(files.contains_key("config.json"));
    assert!(files.contains_key("layers/0.tar"));
    assert_eq!(files["config.json"], image.config_bytes);
    let app_file = entries.iter().find(|e| e.0 == "app/a.txt").unwrap();
    assert_eq!(app_file.1 & 0o777, 0o755);
    assert_eq!((app_file.2, app_file.3), (42, 43));
    assert_eq!(app_file.5.as_deref(), Some("alpha"));
    let link = entries.iter().find(|e| e.0 == "links/link").unwrap();
    assert_eq!(link.4, "a.txt");
    assert_eq!((link.2, link.3), (1234, 5678));
    assert!(!entries.iter().any(|e| e.0.contains("ignored")));
    let beta = entries.iter().find(|e| e.0 == "app/b.txt").unwrap();
    assert_eq!(beta.5.as_deref(), Some("beta"));

    // The same bundle digits verify by config ID.
    assert!(
        bundle
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(&format!(
                "{}.tar",
                image.config_id.strip_prefix("sha256:").unwrap()
            ))
    );

    let oci = dir.path().join("oci");
    export_oci_layout(&image, &oci, "example/test:1").unwrap();
    let index: Value = serde_json::from_slice(&fs::read(oci.join("index.json")).unwrap()).unwrap();
    assert_eq!(
        index["manifests"][0]["annotations"]["org.opencontainers.image.ref.name"],
        "example/test:1"
    );
    let docker = dir.path().join("image.tar");
    export_docker_archive(&image, &docker, &["example/test:1".into()]).unwrap();
    assert!(docker.is_file());

    // Determinism: a fresh store builds byte-identical layers/config IDs.
    let store2 = dir.path().join("store2");
    let mut opts2 = options(&context, &store2);
    opts2.build_args.insert("WHO".into(), "tako".into());
    let image2 = build(opts2).await.unwrap();
    assert_eq!(image.config_id, image2.config_id);
    assert_eq!(
        image.layers.iter().map(|l| &l.diff_id).collect::<Vec<_>>(),
        image2.layers.iter().map(|l| &l.diff_id).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn dockerignore_explicit_source_is_rejected_and_context_ignores_apply() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(context.join("sub")).unwrap();
    fs::write(context.join("keep.txt"), b"keep").unwrap();
    fs::write(context.join("sub/secret.txt"), b"secret").unwrap();
    fs::write(
        context.join(".dockerignore"),
        b"*.txt\n!keep.txt\nsub/secret.txt\n",
    )
    .unwrap();
    fs::write(context.join("Dockerfile"), "FROM scratch\nCOPY . /root/\n").unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let staging = dir.path().join("staging");
    let bundle = export_tako_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    assert!(entries.iter().any(|e| e.0 == "root/keep.txt"));
    assert!(!entries.iter().any(|e| e.0.contains("secret.txt")));

    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\nCOPY secret.txt /secret\n",
    )
    .unwrap();
    // The ignore pattern matches `secret.txt` only at the root; sub/secret.txt
    // still matches no explicit source here, so use the ignored root file.
    fs::write(context.join("secret.txt"), b"no").unwrap();
    let mut opts = options(&context, &dir.path().join("store2"));
    opts.dockerfile = Some(Path::new("Dockerfile").into());
    let error = build(opts).await.unwrap_err().to_string();
    assert!(
        error.contains("no source files were copied") || error.contains("matched no files"),
        "{error}"
    );
}

#[tokio::test]
async fn named_chown_uses_the_stage_passwd_database() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(&context).unwrap();
    fs::write(
        context.join("passwd"),
        "root:x:0:0:root:/root:/bin/sh\nbun:x:1000:1001:bun:/home/bun:/bin/sh\n",
    )
    .unwrap();
    fs::write(context.join("marker"), b"owned").unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch AS base\n\
         COPY passwd /etc/passwd\n\
         FROM base\n\
         COPY --chown=bun marker /owned/marker\n",
    )
    .unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let staging = dir.path().join("staging");
    let bundle = export_tako_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    let marker = entries.iter().find(|e| e.0 == "owned/marker").unwrap();
    assert_eq!((marker.2, marker.3), (1000, 1001));
    assert_eq!(marker.5.as_deref(), Some("owned"));
}

#[tokio::test]
async fn onbuild_triggers_and_healthcheck_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(&context).unwrap();
    fs::write(context.join("marker"), b"triggered-content").unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch AS base\n\
         ONBUILD COPY marker /triggered\n\
         HEALTHCHECK --interval=5s --timeout=2s --retries=3 CMD [\"true\"]\n\
         FROM base\n\
         COPY marker /regular\n",
    )
    .unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let config = &image.config["config"];
    assert_eq!(
        config["Healthcheck"]["Test"],
        serde_json::json!(["CMD", "true"])
    );
    assert_eq!(config["Healthcheck"]["Interval"], 5_000_000_000u64);
    assert_eq!(config["Healthcheck"]["Timeout"], 2_000_000_000u64);
    assert_eq!(config["Healthcheck"]["Retries"], 3);
    assert!(config.get("OnBuild").is_none());
    let staging = dir.path().join("staging");
    let bundle = export_tako_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    assert!(entries.iter().any(|e| e.0 == "triggered"));
    assert!(entries.iter().any(|e| e.0 == "regular"));
}

#[tokio::test]
async fn copy_heredocs_expand_and_write_files_without_a_shell() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(&context).unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\n\
         ENV WHO=world\n\
         COPY <<EOF /expanded.txt\n\
         hello ${WHO}\n\
         EOF\n\
         COPY <<'EOF' /literal.txt\n\
         hello $WHO\n\
         EOF\n",
    )
    .unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let staging = dir.path().join("staging");
    let bundle = export_tako_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    let expanded = entries.iter().find(|e| e.0 == "expanded.txt").unwrap();
    let literal = entries.iter().find(|e| e.0 == "literal.txt").unwrap();
    assert_eq!(expanded.5.as_deref(), Some("hello world\n"));
    assert_eq!(literal.5.as_deref(), Some("hello $WHO\n"));
}

#[tokio::test]
async fn add_extracts_local_tar_archives_into_the_destination_directory() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(&context).unwrap();
    let archive_path = context.join("root.tar");
    let mut builder = tar::Builder::new(File::create(&archive_path).unwrap());
    let data = b"hello-archive\n";
    let mut header = tar::Header::new_gnu();
    header.set_path("app/hello.txt").unwrap();
    header.set_size(data.len() as u64);
    header.set_mode(0o640);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_cksum();
    builder.append(&header, &data[..]).unwrap();
    builder.finish().unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\nADD root.tar /opt/\n",
    )
    .unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let staging = dir.path().join("staging");
    let bundle = export_tako_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    let entry = entries
        .iter()
        .find(|entry| entry.0 == "opt/app/hello.txt")
        .unwrap();
    assert_eq!(entry.1 & 0o7777, 0o640);
    assert_eq!(entry.5.as_deref(), Some("hello-archive\n"));
}

#[tokio::test]
async fn json_copy_expands_environment_and_multisource_order_wins() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(context.join("zdir")).unwrap();
    fs::create_dir_all(context.join("adir")).unwrap();
    fs::write(context.join("zdir/config.json"), b"first").unwrap();
    fs::write(context.join("adir/config.json"), b"later").unwrap();
    fs::write(context.join("marker"), b"json-content").unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\n\
         ENV DEST=/json\n\
         COPY zdir/ adir/ /app/\n\
         COPY [\"marker\", \"${DEST}/renamed\"]\n",
    )
    .unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let staging = dir.path().join("staging");
    let bundle = export_tako_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    let config = entries
        .iter()
        .find(|entry| entry.0 == "app/config.json")
        .unwrap();
    assert_eq!(config.5.as_deref(), Some("later"));
    let renamed = entries
        .iter()
        .find(|entry| entry.0 == "json/renamed")
        .unwrap();
    assert_eq!(renamed.5.as_deref(), Some("json-content"));
}

#[tokio::test]
async fn copy_resolves_source_and_destination_symlinks_within_roots() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(context.join("rootfs/usr/bin")).unwrap();
    fs::write(context.join("rootfs/usr/bin/tool"), b"tool-via-symlink").unwrap();
    unix_fs::symlink("usr/bin", context.join("rootfs/bin")).unwrap();
    unix_fs::symlink("usr/bin", context.join("bin")).unwrap();
    fs::write(context.join("app"), b"dest-via-symlink").unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch AS tools\n\
         COPY rootfs/ /\n\
         FROM scratch AS final\n\
         COPY --from=tools /bin/tool /tool\n\
         COPY bin /bin\n\
         COPY app /bin/app\n\
         CMD [\"/tool\"]\n",
    )
    .unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let staging = dir.path().join("staging");
    let bundle = export_tako_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    let tool = entries.iter().find(|entry| entry.0 == "tool").unwrap();
    assert_eq!(tool.5.as_deref(), Some("tool-via-symlink"));
    let bin = entries.iter().find(|entry| entry.0 == "bin").unwrap();
    assert_eq!(bin.4, "usr/bin");
    let dest = entries
        .iter()
        .find(|entry| entry.0 == "usr/bin/app")
        .unwrap();
    assert_eq!(dest.5.as_deref(), Some("dest-via-symlink"));
}

#[tokio::test]
async fn copy_chown_named_group_with_numeric_uid_and_workdir_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(&context).unwrap();
    fs::write(context.join("group"), b"app:x:1001:\n").unwrap();
    fs::write(context.join("marker"), b"owned").unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\n\
         COPY group /etc/group\n\
         COPY --chown=1000:app marker /owned\n\
         USER 123:456\n\
         WORKDIR /new/nested\n\
         CMD [\"true\"]\n",
    )
    .unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let staging = dir.path().join("staging");
    let bundle = export_tako_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    let marker = entries.iter().find(|entry| entry.0 == "owned").unwrap();
    assert_eq!((marker.2, marker.3), (1000, 1001));
    let workdir = entries
        .iter()
        .find(|entry| entry.0 == "new/nested")
        .unwrap();
    assert_eq!((workdir.2, workdir.3), (123, 456));
    let parent = entries.iter().find(|entry| entry.0 == "new").unwrap();
    assert_eq!((parent.2, parent.3), (123, 456));
}

#[tokio::test]
async fn quoted_double_heredoc_copy_stays_literal() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(&context).unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\n\
         ENV TEMPLATE=expanded\n\
         COPY <<\"EOF\" /literal\n\
         ${TEMPLATE}\n\
         EOF\n",
    )
    .unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let staging = dir.path().join("staging");
    let bundle = export_tako_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    let literal = entries.iter().find(|entry| entry.0 == "literal").unwrap();
    assert_eq!(literal.5.as_deref(), Some("${TEMPLATE}\n"));
}

#[tokio::test]
async fn from_named_service_context_preserves_base_image_config() {
    let dir = tempfile::tempdir().unwrap();
    let base_context = dir.path().join("base");
    let web_context = dir.path().join("web");
    let store = dir.path().join("store");
    fs::create_dir_all(&base_context).unwrap();
    fs::create_dir_all(&web_context).unwrap();
    fs::write(base_context.join("base-marker"), b"base").unwrap();
    fs::write(
        base_context.join("Dockerfile"),
        "FROM scratch\n\
         ENV BASE=yes\n\
         COPY base-marker /base-marker\n\
         CMD [\"/base-marker\"]\n",
    )
    .unwrap();
    let base = build(options(&base_context, &store)).await.unwrap();
    fs::write(web_context.join("web-marker"), b"web").unwrap();
    fs::write(
        web_context.join("Dockerfile"),
        "FROM base\nCOPY web-marker /web-marker\n",
    )
    .unwrap();
    let mut opts = options(&web_context, &store);
    opts.named_contexts
        .insert("base".into(), base_context.clone());
    opts.named_context_bases.insert(
        "base".into(),
        tako_builder::NamedBaseImage {
            config: base.config.clone(),
            layers: base.layers.clone(),
        },
    );
    let image = build(opts).await.unwrap();
    assert_eq!(
        image.config["config"]["Cmd"],
        serde_json::json!(["/base-marker"])
    );
    let env = image.config["config"]["Env"].as_array().unwrap();
    assert!(env.iter().any(|value| value == "BASE=yes"));
    assert_eq!(image.layers.len(), base.layers.len() + 1);
    let staging = dir.path().join("staging");
    let bundle = export_tako_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    assert!(entries.iter().any(|entry| entry.0 == "base-marker"));
    assert!(entries.iter().any(|entry| entry.0 == "web-marker"));
}

#[tokio::test]
async fn frontend_labels_override_dockerfile_labels() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(&context).unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\nLABEL source=dockerfile only=docker\n",
    )
    .unwrap();
    let mut opts = options(&context, &store);
    opts.labels.insert("source".into(), "frontend".into());
    opts.labels.insert("extra".into(), "compose".into());
    let image = build(opts).await.unwrap();
    let labels = &image.config["config"]["Labels"];
    assert_eq!(labels["source"], "frontend");
    assert_eq!(labels["only"], "docker");
    assert_eq!(labels["extra"], "compose");
}

#[tokio::test]
async fn copy_later_file_replaces_earlier_directory_subtree() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(context.join("zdir/config")).unwrap();
    fs::create_dir_all(context.join("adir")).unwrap();
    fs::write(context.join("zdir/config/child"), b"old").unwrap();
    fs::write(context.join("adir/config"), b"later").unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\nCOPY zdir/ adir/ /app/\n",
    )
    .unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let staging = dir.path().join("staging");
    let bundle = export_tako_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    let config = entries
        .iter()
        .find(|entry| entry.0 == "app/config")
        .expect("later file should win");
    assert_eq!(config.5.as_deref(), Some("later"));
    assert!(
        !entries
            .iter()
            .any(|entry| entry.0.starts_with("app/config/"))
    );
}

#[tokio::test]
async fn workdir_follows_existing_directory_symlinks_with_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(context.join("fs/usr/bin")).unwrap();
    unix_fs::symlink("usr/bin", context.join("fs/bin")).unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\n\
         COPY fs/ /\n\
         USER 123:456\n\
         WORKDIR /bin/work\n\
         CMD [\"true\"]\n",
    )
    .unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    assert_eq!(image.config["config"]["WorkingDir"], "/bin/work");
    let staging = dir.path().join("staging");
    let bundle = export_tako_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    let work = entries
        .iter()
        .find(|entry| entry.0 == "usr/bin/work")
        .expect("resolved working directory should be created");
    assert_eq!((work.2, work.3), (123, 456));
    assert!(!entries.iter().any(|entry| entry.0 == "bin/work"));
}

#[tokio::test]
async fn copy_from_follows_final_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(context.join("fs/realdir")).unwrap();
    fs::write(context.join("fs/realdir/file"), b"hi").unwrap();
    unix_fs::symlink("realdir", context.join("fs/linkdir")).unwrap();
    unix_fs::symlink("realdir/file", context.join("fs/linkfile")).unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch AS tools\n\
         COPY fs/ /\n\
         FROM scratch AS final\n\
         COPY --from=tools /linkfile /out/\n\
         COPY --from=tools /linkdir /dir/\n\
         CMD [\"x\"]\n",
    )
    .unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let staging = dir.path().join("staging");
    let bundle = export_tako_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    let copied_file = entries
        .iter()
        .find(|entry| entry.0 == "out/linkfile")
        .expect("symlinked file should be copied under its logical name");
    assert_eq!(copied_file.4, "");
    assert_eq!(copied_file.5.as_deref(), Some("hi"));
    let copied_dir_file = entries
        .iter()
        .find(|entry| entry.0 == "dir/file")
        .expect("symlinked directory contents should be copied");
    assert_eq!(copied_dir_file.5.as_deref(), Some("hi"));
    assert!(!entries.iter().any(|entry| entry.0 == "out/realdir"));
}

#[tokio::test]
async fn named_context_dockerignore_filters_resolved_symlink_logical_path() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let extra = dir.path().join("extra");
    let store = dir.path().join("store");
    fs::create_dir_all(context.join("project")).unwrap();
    fs::create_dir_all(extra.join("realdir")).unwrap();
    fs::write(context.join("marker"), b"ok").unwrap();
    fs::write(extra.join("realdir/file"), b"secret").unwrap();
    unix_fs::symlink("realdir/file", extra.join("linkfile")).unwrap();
    fs::write(extra.join(".dockerignore"), b"linkfile\n").unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\nCOPY --from=extra /linkfile /out/\n",
    )
    .unwrap();
    let mut opts = options(&context, &store);
    opts.named_contexts.insert("extra".into(), extra);
    let error = build(opts).await.unwrap_err().to_string();
    assert!(
        error.contains("no source files were copied") || error.contains("matched no files"),
        "{error}"
    );
}

#[tokio::test]
async fn repeated_multistage_build_skips_extraction_and_rechecks_context_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    let context = dir.path().join("src");
    fs::create_dir(&context).unwrap();
    let recipe = context.join("Dockerfile");
    fs::write(&recipe, "FROM scratch\nCOPY original /original\n").unwrap();
    fs::write(context.join("original"), "base").unwrap();
    let base = build(options(&context, &store)).await.unwrap();
    let mut opts = options(&context, &store);
    opts.named_contexts.insert("base".into(), context.clone());
    opts.named_context_bases.insert(
        "base".into(),
        tako_builder::NamedBaseImage {
            config: base.config.clone(),
            layers: base.layers.clone(),
        },
    );
    let dockerfile = "FROM base AS tools\n\
                      COPY tool /tool\n\
                      FROM tools AS build\n\
                      WORKDIR /app\n\
                      COPY value ./\n\
                      FROM tools\n\
                      WORKDIR /result\n\
                      COPY --from=build --chmod=644 /app/value ./\n";
    fs::write(&recipe, dockerfile).unwrap();
    fs::write(context.join("tool"), "tool").unwrap();
    fs::write(context.join("value"), "one").unwrap();
    let first = build(opts.clone()).await.unwrap();
    let mut trees = fs::read_dir(store.join("lower"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir());
    let lower = trees.next().unwrap();
    assert!(trees.next().is_none());
    assert!(lower.join("original").exists());
    assert!(!lower.join("tool").exists());
    assert!(!lower.join("app").exists());
    let marker = File::open(lower.with_extension("used")).unwrap();
    marker
        .set_modified(std::time::SystemTime::UNIX_EPOCH)
        .unwrap();
    let repeat = build(opts.clone()).await.unwrap();
    assert_eq!(first.config_id, repeat.config_id);
    assert_eq!(first.layers, repeat.layers);
    // No writable stage requested a base on this build.
    assert_eq!(
        marker.metadata().unwrap().modified().unwrap(),
        std::time::SystemTime::UNIX_EPOCH
    );

    fs::write(context.join("value"), "two").unwrap();
    let changed = build(opts.clone()).await.unwrap();
    assert_ne!(changed.config_id, first.config_id);
    let output = dir.path().join("out");
    changed.materialize_rootfs(&output).unwrap();
    assert_eq!(
        fs::read_to_string(output.join("result/value")).unwrap(),
        "two"
    );
    assert!(!lower.join("result").exists());

    fs::write(&recipe, dockerfile.replace("--chmod=644", "--chmod=755")).unwrap();
    let executable = build(opts.clone()).await.unwrap();
    assert_ne!(changed.config_id, executable.config_id);
    opts.no_cache = true;
    assert_eq!(
        build(opts.clone()).await.unwrap().config_id,
        executable.config_id
    );
    opts.no_cache = false;
    fs::write(context.join(".dockerignore"), "value\n").unwrap();
    assert!(build(opts).await.is_err());
}

#[tokio::test]
async fn copy_only_rebuilds_release_unreferenced_layers_during_another_export() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    let context = dir.path().join("context");
    fs::create_dir(&context).unwrap();
    fs::write(context.join("Dockerfile"), "FROM scratch\nCOPY app /app\n").unwrap();
    fs::write(context.join("app"), "first").unwrap();
    let first = build(options(&context, &store)).await.unwrap();
    let path = first.blob_path(&first.layers[0].digest);
    for n in 0..12 {
        fs::write(context.join("app"), format!("worktree change {n}")).unwrap();
        let second = build(options(&context, &store)).await.unwrap();
        assert_ne!(first.config_id, second.config_id);
        let finished = second.blob_path(&second.layers[0].digest);
        drop(second);
        assert!(!finished.exists());
        assert!(path.exists());
    }
    export_tako_bundle(&first, &dir.path().join("export")).unwrap();
    assert!(path.exists());
    drop(first);
    assert_eq!(fs::read_dir(store.join("blobs/sha256")).unwrap().count(), 0);
}
