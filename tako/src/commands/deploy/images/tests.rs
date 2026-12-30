use super::*;
use crate::build::BUN_APP;
use tempfile::TempDir;

#[test]
fn container_release_sdk_is_detected_only_for_sdk_containers_built_from_source() {
    let temp = TempDir::new().unwrap();
    std::fs::write(
        temp.path().join("Cargo.lock"),
        "[[package]]\nname = \"tako\"\nversion = \"0.2.1\"\n",
    )
    .unwrap();
    let detect = |config: &TakoToml| container_release_sdk(config, temp.path(), temp.path());

    let dockerfile = TakoToml {
        container: Some("Dockerfile".to_string()),
        ..Default::default()
    };
    let sdk = detect(&dockerfile).expect("SDK container built from source");
    assert_eq!(
        (
            sdk.language.as_str(),
            sdk.name.as_str(),
            sdk.version.as_str()
        ),
        ("rust", "tako", "0.2.1")
    );

    // The local files say nothing about a prebuilt image.
    let image = TakoToml {
        image: Some("ghcr.io/example/app:1".to_string()),
        ..Default::default()
    };
    assert_eq!(detect(&image), None);

    let mut plain = dockerfile.clone();
    plain.container_options.sdk = false;
    assert_eq!(detect(&plain), None);
}

#[test]
fn scoped_build_uses_provisioned_bindings_without_requiring_admin_credentials() {
    let project = TempDir::new().unwrap();
    let config = toml::from_str::<TakoToml>(
        r#"
name="app"
[envs.production]
routes=["*.example.test"]
ssl="cloudflare"
"#,
    )
    .unwrap();
    let _ = project;
    // Neither kind of deploy sends the Cloudflare token: servers supply it
    // from the pinned secret snapshot.
    let bindings = deployment_bindings(&config, "production").unwrap();
    assert_eq!(bindings.ssl.provider, config.get_ssl_provider("production"));
    assert!(bindings.ssl.cloudflare_api_token.is_none());
    assert!(bindings.storages.is_empty());
}

#[tokio::test]
async fn registry_release_stages_only_manifest_and_retains_worker_overrides() {
    let project = TempDir::new().unwrap();
    let app = project.path();
    std::fs::write(app.join("source.txt"), "private").unwrap();
    std::fs::create_dir(app.join("public")).unwrap();
    let config = TakoToml::parse(
        r#"
image = "registry.example/app:latest"
install = ["npm", "ci", "--omit=dev"]
release = "./migrate 'a b'"
[workflows]
run = ["./worker"]
[servers.lax.workflows]
concurrency = 8
run = ["./custom"]
"#,
    )
    .unwrap();
    let groups = super::super::task_tree::build_image_target_groups(
        &[("lax".into(), "linux/amd64".into())],
        true,
    );
    let result = prepare_build_phase(
        app.into(),
        app.into(),
        app.into(),
        "app".into(),
        "production".into(),
        config,
        "container".into(),
        BuildAdapter::Unknown,
        Default::default(),
        groups,
        None,
        None,
    )
    .await
    .unwrap();
    let path = result.images_by_platform["linux/amd64"].clone();
    assert_eq!(std::fs::read_dir(&path).unwrap().count(), 1);
    let manifest: super::super::manifest::ImageReleaseManifest =
        serde_json::from_slice(&std::fs::read(path.join("app.json")).unwrap()).unwrap();
    assert_eq!(manifest.public_dir, None);
    assert_eq!(manifest.install.unwrap(), ["npm", "ci", "--omit=dev"]);
    assert_eq!(manifest.hook.unwrap(), ["./migrate", "a b"]);
    assert_eq!(manifest.workers["default"].command, ["./worker"]);
    assert_eq!(
        manifest.server_workers["lax"]["default"].command,
        ["./custom"]
    );
    assert_eq!(manifest.server_workers["lax"]["default"].concurrency, 8);
    assert_eq!(manifest.version, result.version);
    drop(result);
    assert!(!path.exists());
}

#[tokio::test]
async fn platform_artifact_packages_pinned_compose_without_building() {
    use crate::cli::{Cli, Commands};
    use clap::Parser;
    let project = TempDir::new().unwrap();
    let app = project.path();
    std::fs::write(
        app.join("compose.yaml"),
        "services:\n  web:\n    build: ./unavailable\n    x-tako: {http: true}\n",
    )
    .unwrap();
    let mut config = TakoToml {
        compose: Some(tako_compose::load_config(app, "compose.yaml").unwrap()),
        ..Default::default()
    };
    let repo = "ghcr.io/team/project";
    let digest = format!("{repo}-web@sha256:{}", "a".repeat(64));
    let cli = Cli::try_parse_from(["tako", "deploy", "--platform", "--artifact", "v1"]).unwrap();
    let Some(Commands::Deploy { mut images, .. }) = cli.command else {
        panic!("Expected deploy")
    };
    images
        .use_placement(
            repo,
            &std::collections::BTreeMap::from([("web".into(), digest.clone())]),
            true,
        )
        .unwrap();
    let overrides = images.apply(&mut config).unwrap();
    let groups = super::super::task_tree::build_image_target_groups(
        &[
            ("lax".into(), "linux/amd64".into()),
            ("fra".into(), "linux/arm64".into()),
        ],
        true,
    );
    let result = prepare_build_phase(
        app.into(),
        app.into(),
        app.into(),
        "demo".into(),
        "production".into(),
        config,
        "container".into(),
        BuildAdapter::Unknown,
        overrides,
        groups,
        None,
        None,
    )
    .await
    .unwrap();
    assert!(result.published.is_empty());
    let path = &result.images_by_platform["linux/amd64"];
    assert_eq!(path, &result.images_by_platform["linux/arm64"]);
    let model: serde_json::Value =
        serde_json::from_slice(&std::fs::read(path.join("app/compose.yaml")).unwrap()).unwrap();
    let web = &model["services"]["web"];
    assert_eq!(web["image"], digest);
    assert!(web.get("build").is_none());
    assert!(!path.join("images").exists());
}

#[test]
fn promoted_generated_image_retains_preset_only_assets() {
    use crate::cli::{Cli, Commands};
    use clap::Parser;

    let _home = crate::network::tests::TestHome::new();
    // Pin the real preset locally so this test needs neither GitHub nor a builder.
    crate::build::preset_cache::write_cached(
        env!("CARGO_PKG_REPOSITORY").trim_start_matches("https://github.com/"),
        "abc1234",
        "presets/javascript.toml",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../presets/javascript.toml"
        )),
    )
    .unwrap();
    let project = TempDir::new().unwrap();
    let app = project.path();
    let mut config = TakoToml::parse(
        "runtime='bun'\ncompile=true\npreset='tanstack-start@abc1234'\nrelease='migrate.ts example'",
    )
    .unwrap();
    let preset = super::super::config::resolve_build_preset_ref(app, &config).unwrap();
    let adapter =
        super::super::config::resolve_effective_build_adapter(app, &config, &preset).unwrap();
    let digest = format!("registry.example/demo@sha256:{}", "a".repeat(64));
    let cli = Cli::try_parse_from(["tako", "deploy", "--image", &digest]).unwrap();
    let Some(Commands::Deploy { images, .. }) = cli.command else {
        panic!("Expected deploy")
    };
    let overrides = images.apply(&mut config).unwrap();
    let groups = super::super::task_tree::build_image_target_groups(
        &[("lax".into(), "linux/amd64".into())],
        true,
    );
    let result = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(prepare_build_phase(
            app.into(),
            app.into(),
            app.into(),
            "demo".into(),
            "production".into(),
            config,
            preset,
            adapter,
            overrides,
            groups,
            None,
            None,
        ))
        .unwrap();
    let manifest: super::super::manifest::ImageReleaseManifest = serde_json::from_slice(
        &std::fs::read(result.images_by_platform["linux/amd64"].join("app.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest.container_image.as_deref(), Some(digest.as_str()));
    assert_eq!(manifest.public_dir.as_deref(), Some("/tako-public"));
    assert_eq!(manifest.hook.unwrap(), [BUN_APP, "example"]);
}

#[tokio::test]
async fn bun_sdk_roles_share_the_compiled_binary_and_preserve_hook_arguments() {
    let app = TempDir::new().unwrap();
    let workflows = app.path().join("src/workflows");
    std::fs::create_dir_all(&workflows).unwrap();
    std::fs::write(
        workflows.join("notify.ts"),
        r#"export default defineWorkflow("notify", { worker: "email", handler: async () => {} });"#,
    )
    .unwrap();
    let config = TakoToml::parse(
        r#"
runtime = "bun"
compile = true
main = "index.ts"
app_root = "src"
release = "production.ts"
[envs.staging]
route = "staging.example.com"
release = "./scripts/migrate.ts 'one two' --dry-run"
[servers.lax.workflows]
run = ["./worker"]
"#,
    )
    .unwrap();
    let roles = roles::resolve(&config, app.path(), "staging", BuildAdapter::Bun).unwrap();
    let recipe = generated_recipe(&config, app.path(), "bun", BuildAdapter::Bun, &roles)
        .await
        .unwrap();
    assert_eq!(recipe.bun_hook.as_deref(), Some("scripts/migrate.ts"));
    assert_eq!(roles.hook.unwrap(), [BUN_APP, "one two", "--dry-run"]);
    assert_eq!(roles.workers["default"].command, [BUN_APP]);
    assert_eq!(roles.workers["email"].command, [BUN_APP]);
    assert_eq!(roles.server_workers["lax"]["email"].command, ["./worker"]);
    assert_eq!(recipe.programs, ["./worker".into()].into());
}

#[test]
fn compiled_bun_rejects_interpreter_commands_for_hooks_and_workers() {
    let app = TempDir::new().unwrap();
    for source in [
        "release='bun run migrate'",
        "[workflows]\nrun=['node', 'worker.js']",
        "[servers.lax.workflows]\nrun=['/usr/local/bin/bun', 'worker.ts']",
    ] {
        let config = TakoToml::parse(&format!("compile=true\n{source}")).unwrap();
        let resolve = |runtime| roles::resolve(&config, app.path(), "production", runtime);
        assert!(
            resolve(BuildAdapter::Bun)
                .err()
                .unwrap()
                .contains("Dockerfile")
        );
        assert!(resolve(BuildAdapter::Unknown).is_ok());
    }
}

#[test]
fn generated_source_images_dispatch_hooks_and_workers_using_the_runtime() {
    let app = TempDir::new().unwrap();
    let workflows = app.path().join("src/workflows");
    std::fs::create_dir_all(&workflows).unwrap();
    std::fs::write(workflows.join("notify.ts"), "export default {};").unwrap();
    for runtime in [BuildAdapter::Node, BuildAdapter::Bun] {
        let config = TakoToml::parse("release=\"./migrate.ts 'one two' --dry-run\"").unwrap();
        let roles = roles::resolve(&config, app.path(), "production", runtime).unwrap();
        assert_eq!(roles.bun_hook.as_deref(), Some("migrate.ts"));
        let mut command = ImageRecipe::js_dispatcher(runtime);
        assert_eq!(roles.workers["default"].command, command);
        command.extend(["one two".to_owned(), "--dry-run".to_owned()]);
        assert_eq!(roles.hook.unwrap(), command);
        let config =
            TakoToml::parse("release='node migrate.js'\n[workflows]\nrun=['node','worker.js']")
                .unwrap();
        let roles = roles::resolve(&config, app.path(), "production", runtime).unwrap();
        assert_eq!(roles.hook.unwrap(), ["node", "migrate.js"]);
        assert_eq!(roles.workers["default"].command, ["node", "worker.js"]);
    }
}

#[test]
fn generated_images_keep_the_built_install_command_on_promotion() {
    let config = TakoToml::parse("install=false").unwrap();
    assert_eq!(
        install_override(&config, BuildAdapter::Unknown),
        Some(vec![])
    );
    assert_eq!(install_override(&config, BuildAdapter::Node), None);
}

#[test]
fn bun_hook_paths_are_restricted_to_the_project() {
    let app = TempDir::new().unwrap();
    for path in ["../migrate.ts", "/migrate.js"] {
        let config = TakoToml::parse(&format!("release='{path}'")).unwrap();
        assert!(roles::resolve(&config, app.path(), "production", BuildAdapter::Bun).is_err());
    }
}

#[tokio::test]
#[ignore = "requires Docker Buildx with registry access"]
async fn generated_go_image_exports_a_real_platform_image() {
    let project = TempDir::new().unwrap();
    let app = project.path();
    std::fs::write(
        app.join("go.mod"),
        "module example.com/fixture\n\ngo 1.21\n",
    )
    .unwrap();
    std::fs::write(app.join("main.go"), "package main\nfunc main() {}\n").unwrap();
    let config = TakoToml::parse("runtime = 'go'\n[container_options]\nsdk = false").unwrap();
    let platform = if cfg!(target_arch = "aarch64") {
        "linux/arm64"
    } else {
        "linux/amd64"
    };
    let groups = super::super::task_tree::build_image_target_groups(
        &[("server".into(), platform.into())],
        false,
    );
    let built = prepare_build_phase(
        app.into(),
        app.into(),
        app.into(),
        "fixture".into(),
        "production".into(),
        config,
        "go".into(),
        BuildAdapter::Go,
        Default::default(),
        groups,
        None,
        None,
    )
    .await
    .unwrap();
    let path = &built.images_by_platform[platform];
    let manifest: super::super::manifest::ImageReleaseManifest =
        serde_json::from_slice(&std::fs::read(path.join("app.json")).unwrap()).unwrap();
    let digest = tako_compose::image_bundle::validate_image_id(
        manifest.container_image_id.as_deref().unwrap(),
    )
    .unwrap();
    assert!(path.join(format!("images/{digest}.tar")).is_file());
    assert_eq!(std::fs::read_dir(path).unwrap().count(), 2);
}

#[tokio::test]
#[ignore = "requires Docker Buildx"]
async fn dockerfile_archives_use_each_target_image_and_omit_the_context() {
    use tako_compose::image_bundle::{transfer, validate_image_id};
    let project = TempDir::new().unwrap();
    let app = project.path();
    // No RUN instructions, so cross-platform export needs neither emulation
    // nor a registry. Only the marker belongs in the single image layer.
    std::fs::write(
        app.join("Dockerfile"),
        "FROM scratch\nCOPY marker /marker\n",
    )
    .unwrap();
    std::fs::write(app.join("marker"), "image content").unwrap();
    std::fs::write(app.join("server.conf"), "outside the image").unwrap();
    let platforms = ["linux/amd64", "linux/arm64"];
    let groups = super::super::task_tree::build_image_target_groups(
        &[
            ("a".into(), platforms[0].into()),
            ("b".into(), platforms[1].into()),
        ],
        false,
    );
    let built = prepare_build_phase(
        app.into(),
        app.into(),
        app.into(),
        "demo".into(),
        "production".into(),
        TakoToml::parse("container = 'Dockerfile'").unwrap(),
        "container".into(),
        BuildAdapter::Unknown,
        Default::default(),
        groups,
        None,
        None,
    )
    .await
    .unwrap();
    let mut ids = std::collections::BTreeSet::new();
    for platform in platforms {
        let stage = &built.images_by_platform[platform];
        assert_eq!(std::fs::read_dir(stage).unwrap().count(), 2);
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(stage.join("app.json")).unwrap()).unwrap();
        assert_eq!(manifest["version"], built.version);
        let id = manifest["container_image_id"].as_str().unwrap();
        assert!(ids.insert(id.to_string()));
        let digest = validate_image_id(id).unwrap();
        let path = stage.join(format!("images/{digest}.tar"));
        let mut archive = tar::Archive::new(std::fs::File::open(path).unwrap());
        let mut entries = archive.entries().unwrap().map(Result::unwrap);
        assert_eq!(
            entries.next().unwrap().path().unwrap(),
            Path::new("manifest.json")
        );
        let config: serde_json::Value = serde_json::from_reader(entries.next().unwrap()).unwrap();
        assert_eq!(
            config["architecture"],
            platform.strip_prefix("linux/").unwrap()
        );
        let layer = zstd::stream::read::Decoder::new(entries.next().unwrap()).unwrap();
        let mut fs = tar::Archive::new(layer);
        let names = fs
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(names, [Path::new("marker")]);
        assert!(entries.next().is_none());
        let cached = transfer::cached_layers(stage).unwrap();
        assert_eq!(cached.len(), 1);
        let upload =
            transfer::prepare_with_cache(stage, "demo/production", &built.version, &cached)
                .unwrap();
        assert_eq!(
            upload.expanded_size - upload.size,
            *cached.values().next().unwrap()
        );
    }
}

mod benchmark;

#[test]
fn package_downloads_follow_the_app_across_git_worktrees() {
    let dir = TempDir::new().unwrap();
    let main = dir.path().join("repo");
    let linked = dir.path().join("linked");
    std::fs::create_dir_all(main.join("web")).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(&main)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&[
        "-c",
        "user.name=test",
        "-c",
        "user.email=test@example.test",
        "commit",
        "--no-gpg-sign",
        "--allow-empty",
        "-m",
        "fixture",
    ]);
    git(&["worktree", "add", "--detach", linked.to_str().unwrap()]);
    std::fs::create_dir(linked.join("web")).unwrap();
    std::fs::write(linked.join("web/package.json"), "{}").unwrap();
    let scope = package_cache_scope(&main.join("web"));
    assert_eq!(scope, package_cache_scope(&linked.join("web")));
    assert_ne!(scope, package_cache_scope(&main));
    assert_ne!(scope, package_cache_scope(dir.path()));
}
