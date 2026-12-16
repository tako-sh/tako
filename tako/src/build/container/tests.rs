use super::*;
use std::fs;
use tempfile::TempDir;

fn recipe(runtime: BuildAdapter, main: &str) -> ImageRecipe {
    ImageRecipe {
        bun_hook: None,
        runtime,
        main: main.into(),
        assets: vec![],
        programs: Default::default(),
    }
}

#[test]
fn cargo_workspace_selects_named_binary_and_requires_lockfile() {
    let root = TempDir::new().unwrap();
    let app = root.path().join("services/web");
    fs::create_dir_all(app.join("src/bin")).unwrap();
    fs::write(app.join("Cargo.toml"), "[package]\nname = 'web'").unwrap();
    fs::write(app.join("src/main.rs"), "fn main() {}").unwrap();
    fs::write(app.join("src/bin/admin.rs"), "fn main() {}").unwrap();
    let render = |name| {
        recipe(BuildAdapter::Rust, name).render(
            root.path(),
            Path::new("services/web"),
            &TakoToml::default(),
        )
    };
    assert!(render("web").unwrap_err().contains("Cargo.lock"));
    fs::write(root.path().join("Cargo.lock"), "").unwrap();
    assert!(render("").unwrap_err().contains("binary name"));
    assert!(render("../admin").is_err());
    let dockerfile = render("admin").unwrap();
    assert!(dockerfile.contains("WORKDIR /app/services/web"));
    assert!(dockerfile.contains("cargo build --release --locked --target-dir /cargo-output"));
    assert!(dockerfile.contains(r#""tako-cargo","app","--bin","admin""#));
    assert!(dockerfile.contains("COPY --from=build /out/ /app/"));
    assert!(dockerfile.ends_with("CMD [\"./app\"]\n"));
}

#[test]
fn go_builds_http_and_worker_in_linux_and_copies_assets_and_selected_files() {
    let root = TempDir::new().unwrap();
    fs::create_dir_all(root.path().join("cmd/worker")).unwrap();
    fs::write(root.path().join("cmd/worker/main.go"), "package main").unwrap();
    let config = TakoToml::parse("[build]\ninclude = ['private/**']").unwrap();
    fs::create_dir_all(root.path().join("cmd/migrate")).unwrap();
    fs::write(root.path().join("cmd/migrate/main.go"), "package main").unwrap();
    let mut recipe = recipe(BuildAdapter::Go, "web");
    recipe.programs.insert("migrate".into());
    recipe.assets.push("dist".into());
    let dockerfile = recipe.render(root.path(), Path::new(""), &config).unwrap();
    assert!(dockerfile.contains(r#""-o","/out/web",".""#));
    assert!(dockerfile.contains(r#""/out/worker","./cmd/worker""#));
    assert!(dockerfile.contains(r#""/out/migrate","./cmd/migrate""#));
    assert_eq!(
        dockerfile.matches(r#"RUN --mount=type=cache,target=/root/.cache/go-build ["go","build","-trimpath","-buildvcs=false""#).count(),
        3
    );
    assert!(dockerfile.contains("private/**"));
    let assets = dockerfile.find("COPY --from=build /tako-public/").unwrap();
    assert!(assets < dockerfile.find("COPY --from=build /out/").unwrap());
    assert!(!dockerfile.contains("CGO_ENABLED=0"));
    assert!(dockerfile.ends_with("CMD [\"./web\"]\n"));
}

#[cfg(target_os = "linux")]
#[test]
fn generated_image_collects_runtime_files_like_input_staging() {
    let project = TempDir::new().unwrap();
    let staged = TempDir::new().unwrap();
    let out = TempDir::new().unwrap();
    let config = TakoToml::parse(
        "[build]\ninclude = [' **/*.sql ', '!skip.sql', 'docs/*.txt', 'data/', 'empty/**']",
    )
    .unwrap();
    let dockerfile = recipe(BuildAdapter::Go, "web")
        .render(project.path(), Path::new(""), &config)
        .unwrap();
    // Simulate files written by build stages after the Dockerfile was rendered.
    let files = [
        ("schema.sql", true),
        ("sql/one/two/migration.sql", true),
        ("sql/with spaces\nand newlines.sql", true),
        ("skip.sql", false),
        ("sql/skip.sql", false),
        ("docs/readme.txt", true),
        ("docs/nested/readme.txt", false),
        ("data/a/b.json", true),
        ("data/a/skip.sql", false),
        ("node_modules/vendor/schema.sql", false),
        ("unrelated.txt", false),
    ];
    for (name, _) in files {
        let path = project.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, name).unwrap();
    }
    fs::write(project.path().join(".gitignore"), "*.txt\n*.sql\n").unwrap();
    crate::build::copy_build_files(project.path(), staged.path(), &config.build.include).unwrap();
    let args = dockerfile
        .lines()
        .filter_map(|line| line.strip_prefix("RUN "))
        .filter(|line| line.starts_with('['))
        .map(|line| serde_json::from_str::<Vec<String>>(line).unwrap())
        .find(|args| args.get(3).is_some_and(|arg| arg == "include"))
        .unwrap();
    assert_eq!(args[4], "/out");
    let status = std::process::Command::new(&args[0])
        .args(&args[1..4])
        .arg(out.path())
        .args(&args[5..])
        .current_dir(project.path())
        .status()
        .unwrap();
    assert!(status.success());
    for (name, expected) in files {
        assert_eq!(staged.path().join(name).is_file(), expected, "{name}");
        assert_eq!(out.path().join(name).is_file(), expected, "{name}");
    }
}

#[test]
fn stages_and_commands_preserve_argument_boundaries_without_dockerfile_injection() {
    let root = TempDir::new().unwrap();
    let app = root.path().join("apps/web");
    fs::create_dir_all(&app).unwrap();
    let mut config = TakoToml::parse(
        r#"
start = ["bun", "entry file.ts", "$VAR"]
[[build_stages]]
install = "prepare"
run = "echo hello\nFROM scratch"
cwd = "../.."
[[build_stages]]
run = "finish"
"#,
    )
    .unwrap();
    let render = |config: &TakoToml| {
        recipe(BuildAdapter::Bun, "").render(root.path(), Path::new("apps/web"), config)
    };
    let file = render(&config).unwrap();
    assert_eq!(file.lines().filter(|l| l.starts_with("FROM ")).count(), 2);
    assert!(file.find("prepare").unwrap() < file.find("echo hello").unwrap());
    assert!(file.find("echo hello").unwrap() < file.find("finish").unwrap());
    assert!(file.contains(r#""--outfile=/tako-bin/tako-app","./entry file.ts""#));
    assert!(file.ends_with("CMD [\"/usr/local/bin/tako-app\",\"$VAR\"]\n"));
    config.build_stages[0].cwd = Some("../../..".into());
    assert!(render(&config).unwrap_err().contains("workspace"));
}

#[test]
fn go_prefetch_requires_a_self_contained_module() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    fs::write(root.join("go.sum"), "").unwrap();
    let render = |replace: &str| {
        fs::write(
            root.join("go.mod"),
            format!("module example.com/app\ngo 1.24\nrequire example.com/lib v1.0.0\n{replace}\n"),
        )
        .unwrap();
        recipe(BuildAdapter::Go, "web")
            .render(root, Path::new(""), &TakoToml::default())
            .unwrap()
    };
    let download = r#"["go","mod","download"]"#;
    let plain = render("");
    assert!(plain.find(download).unwrap() < plain.find("COPY . .").unwrap());
    for directive in [
        "replace example.com/lib => ./lib",
        "\treplace (\n example.com/lib => ./lib\n)",
    ] {
        let file = render(directive);
        assert!(!file.contains(download));
        assert!(file.find("COPY . .").unwrap() < file.find(r#"["go","build""#).unwrap());
    }
}

#[test]
fn bun_uses_builder_only_for_dependencies_and_compilation() {
    let root = TempDir::new().unwrap();
    let app = root.path().join("apps/web");
    fs::create_dir_all(&app).unwrap();
    fs::write(
        app.join("package.json"),
        r#"{"scripts":{"build":"build"}} "#,
    )
    .unwrap();
    let config = TakoToml::parse("[build]\ninclude=['migrations/input.txt']").unwrap();
    let mut recipe = recipe(BuildAdapter::Bun, "dist/server.mjs");
    recipe.bun_hook = Some("migrations/run.ts".into());
    recipe.assets.push("public".into());
    recipe.programs.insert("./worker".into());
    let render = || recipe.render(root.path(), Path::new("apps/web"), &config);
    assert!(render().unwrap_err().contains("lockfile"));
    fs::write(root.path().join("bun.lock"), "").unwrap();
    let file = render().unwrap();
    let (build, runtime) = file
        .split_once("FROM debian:bookworm-slim@sha256:")
        .unwrap();
    assert!(build.starts_with("FROM oven/bun:"));
    assert_eq!(build.matches("bun install --frozen-lockfile").count(), 1);
    assert!(
        build.find(r#"["bun","run","build"]"#).unwrap() < build.find("startBunRelease").unwrap()
    );
    assert!(build.contains("dist/server.mjs"));
    assert!(build.contains("migrations/run.ts"));
    assert!(build.contains("migrations/input.txt"));
    assert!(build.contains("/out/worker"));
    assert!(build.contains(r#""--compile","--bytecode","--format=esm","--target=bun""#));
    assert_eq!(build.matches("--compile\"").count(), 1);
    assert!(runtime.contains("COPY --from=build /out/ /app/"));
    assert!(runtime.contains("COPY --from=build /tako-bin/ /usr/local/bin/"));
    assert!(runtime.contains("COPY --from=build /tako-public/ /tako-public/"));
    assert!(!runtime.contains("node_modules"));
    assert!(!runtime.contains("COPY --from=build /app/"));
    assert!(runtime.contains("TAKO_RELEASE_ROLE=http"));
    assert!(runtime.ends_with("CMD [\"/usr/local/bin/tako-app\"]\n"));
}

#[test]
fn bun_preserves_dependency_cache_without_skipping_implicit_native_builds() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("package.json"), r#"{"name":"addon"}"#).unwrap();
    fs::write(root.path().join("bun.lock"), "").unwrap();
    let render = || {
        recipe(BuildAdapter::Bun, "index.ts")
            .render(root.path(), Path::new(""), &TakoToml::default())
            .unwrap()
    };
    let plain = render();
    let install = "bun install --frozen-lockfile";
    assert!(plain.find(install).unwrap() < plain.find("COPY . .").unwrap());

    fs::write(root.path().join("binding.gyp"), r#"{"targets":[]}"#).unwrap();
    let native = render();
    assert!(!native.contains("COPY package.json"));
    assert!(native.find("COPY . .").unwrap() < native.find(install).unwrap());
}

#[test]
fn custom_bun_http_scripts_keep_their_main_and_separate_sdk_hook() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("bun.lock"), "").unwrap();
    let mut recipe = recipe(BuildAdapter::Bun, "");
    recipe.bun_hook = Some("release.ts".into());
    let render = |start: &str| {
        let config = TakoToml::parse(&format!("start={start}")).unwrap();
        recipe.render(root.path(), Path::new(""), &config)
    };
    let file = render("['bun','run','http.ts','two words']").unwrap();
    assert!(file.contains("--outfile=/tako-bin/tako-app"));
    assert!(file.contains(r#""--outfile=/tako-bin/tako-http","./http.ts""#));
    assert!(file.ends_with("CMD [\"/usr/local/bin/tako-http\",\"two words\"]\n"));
    for start in [
        "['bun','run','start']",
        "['bun','--watch','app.ts']",
        "['/usr/bin/node','app.js']",
    ] {
        assert!(render(start).unwrap_err().contains("Dockerfile"));
    }
}

#[test]
fn bun_compiler_generates_static_lazy_imports_for_every_sdk_role() {
    let root = TempDir::new().unwrap();
    for dir in [
        "channels",
        "presence",
        "stores",
        "network-handlers",
        "workflows",
    ] {
        let directory = root.path().join("server").join(dir);
        fs::create_dir_all(&directory).unwrap();
        for name in ["entry.ts", "types.d.ts", "_ignored.ts"] {
            fs::write(directory.join(name), "").unwrap();
        }
    }
    fs::write(root.path().join("bun.lock"), "").unwrap();
    let unusual = "quoted\"<>\u{2028}\u{2029}.ts";
    fs::write(root.path().join("server/channels").join(unusual), "").unwrap();
    fs::write(root.path().join("index.ts"), "").unwrap();
    let config = TakoToml::parse("app_root='server'").unwrap();
    let mut recipe = recipe(BuildAdapter::Bun, "index.ts");
    recipe.bun_hook = Some("migrate.ts".into());
    let file = recipe.render(root.path(), Path::new(""), &config).unwrap();
    let run = file
        .lines()
        .find(|line| line.contains("startBunRelease"))
        .unwrap();
    let args: Vec<String> = serde_json::from_str(run.strip_prefix("RUN ").unwrap()).unwrap();
    let result = std::process::Command::new(&args[0])
        .args(&args[1..])
        .current_dir(root.path())
        .status();
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        result => assert!(result.unwrap().success()),
    }
    let entry = fs::read_to_string(root.path().join(".tako-release.generated.mjs")).unwrap();
    assert!(entry.contains(r#"app: () => import("./index.ts")"#));
    assert!(entry.contains(r#"hook: () => import("./migrate.ts")"#));
    assert_eq!(entry.matches("entry.ts\")").count(), 5);
    assert!(entry.contains(r#"file: "quoted\"\u003c\u003e\u2028\u2029.ts""#));
    assert!(entry.contains(r#"import("./server/channels/quoted\"\u003c\u003e\u2028\u2029.ts")"#));
    assert!(!entry.contains("types.d.ts"));
    assert!(!entry.contains("_ignored"));
}

#[test]
fn cargo_caches_only_git_and_registry_dependencies_across_rust_steps() {
    let temp = TempDir::new().unwrap();
    let app = temp.path();
    fs::create_dir_all(app.join("src/bin")).unwrap();
    fs::write(app.join("Cargo.lock"), "").unwrap();
    fs::write(app.join("Cargo.toml"), "[package]\nname='web'").unwrap();
    fs::write(app.join("src/main.rs"), "fn main() {}").unwrap();
    fs::write(app.join("src/bin/worker.rs"), "fn main() {}").unwrap();
    let mut recipe = recipe(BuildAdapter::Rust, "web");
    recipe.programs.insert("./worker".into());
    for (config, expected_steps) in [
        (TakoToml::default(), 1),
        (
            TakoToml::parse("[build]\ninstall='cargo fetch --locked'\nrun='cargo build --locked'")
                .unwrap(),
            2,
        ),
    ] {
        let file = recipe.render(app, Path::new(""), &config).unwrap();
        let (builder, runtime) = file.split_once("FROM debian:").unwrap();
        let steps = builder
            .lines()
            .filter(|line| line.contains("type=cache"))
            .collect::<Vec<_>>();
        assert_eq!(steps.len(), expected_steps);
        if config.build.run.is_none() {
            assert_eq!(builder.matches("cargo build --release --locked").count(), 1);
            assert!(steps[0].contains(r#""--bin","web","--bin","worker""#));
            assert!(steps[0].contains("trap 'rm -rf -- /cargo-output' EXIT"));
            assert_eq!(
                builder
                    .lines()
                    .filter(|line| line.contains("/cargo-output"))
                    .count(),
                1
            );
        } else {
            assert!(!builder.contains("/cargo-output"));
        }
        for step in steps {
            assert_eq!(step.matches("--mount=type=cache").count(), 2);
            assert!(step.contains("target=/usr/local/cargo/registry,sharing=locked"));
            assert!(step.contains("target=/usr/local/cargo/git,sharing=locked"));
            assert!(step.contains("cargo"));
        }
        assert!(!runtime.contains("/usr/local/cargo"));
        assert!(!runtime.contains("type=cache"));
    }
}

#[test]
fn rust_binary_output_path_is_a_positional_argument() {
    let app = TempDir::new().unwrap();
    fs::write(app.path().join("Cargo.lock"), "").unwrap();
    fs::write(app.path().join("Cargo.toml"), "[package]\nname='web'").unwrap();
    let output = "bin/web $(touch unexpected)";
    let config = TakoToml {
        start: vec![format!("./{output}")],
        ..TakoToml::default()
    };
    let file = recipe(BuildAdapter::Rust, "web")
        .render(app.path(), Path::new(""), &config)
        .unwrap();
    let step = file
        .lines()
        .find_map(|line| line.strip_prefix(rust::CARGO_RUN))
        .unwrap();
    let args: Vec<String> = serde_json::from_str(step).unwrap();
    assert_eq!(&args[4..], &[output, "--bin", "web"]);
    assert!(!args[2].contains(output));
    assert!(args[2].contains(r#""/out/$entry""#));
}
