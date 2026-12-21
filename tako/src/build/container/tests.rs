use super::*;
use std::fs;
use tempfile::TempDir;

fn recipe(runtime: BuildAdapter, main: &str) -> ImageRecipe {
    ImageRecipe {
        cache_scope: "example".into(),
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
fn cargo_recipe_uses_the_single_binary_target_when_main_is_omitted() {
    let root = TempDir::new().unwrap();
    let app = root.path();
    fs::write(app.join("Cargo.lock"), "").unwrap();
    fs::write(
        app.join("Cargo.toml"),
        "[package]\nname = 'users'\n\n[[bin]]\nname = 'server'\npath = 'src/server.rs'\n",
    )
    .unwrap();
    fs::create_dir_all(app.join("src")).unwrap();
    fs::write(app.join("src/server.rs"), "fn main() {}\n").unwrap();
    let dockerfile = recipe(BuildAdapter::Rust, "")
        .render(app, Path::new(""), &TakoToml::default())
        .unwrap();
    assert!(dockerfile.contains(r#""--bin","server""#));
}

#[test]
fn cargo_recipe_uses_build_cwd_for_manifest_and_lockfile() {
    let root = TempDir::new().unwrap();
    let app = root.path();
    fs::write(app.join("Cargo.lock"), "").unwrap();
    fs::create_dir_all(app.join("services/api/src")).unwrap();
    fs::write(
        app.join("services/api/Cargo.toml"),
        "[package]\nname = 'api'\nversion = '0.1.0'\n",
    )
    .unwrap();
    fs::write(app.join("services/api/src/main.rs"), "fn main() {}\n").unwrap();
    let config = TakoToml::parse("[build]\ncwd = 'services/api'").unwrap();
    let dockerfile = recipe(BuildAdapter::Rust, "")
        .render(app, Path::new(""), &config)
        .unwrap();
    let build = dockerfile.find(r#""--bin","api""#).unwrap();
    let cwd = dockerfile.find("WORKDIR /app/services/api").unwrap();
    assert!(cwd < build);
    assert!(dockerfile[build..].contains("WORKDIR /app\n"));
}

#[test]
fn cargo_recipe_finds_the_manifest_in_an_ancestor_of_build_cwd() {
    let root = TempDir::new().unwrap();
    let app = root.path();
    fs::write(app.join("Cargo.lock"), "").unwrap();
    fs::create_dir_all(app.join("src")).unwrap();
    fs::create_dir_all(app.join("subdir")).unwrap();
    fs::write(
        app.join("Cargo.toml"),
        "[package]\nname = 'api'\nversion = '0.1.0'\n",
    )
    .unwrap();
    fs::write(app.join("src/main.rs"), "fn main() {}\n").unwrap();
    let config = TakoToml::parse("[build]\ncwd = 'subdir'").unwrap();
    let dockerfile = recipe(BuildAdapter::Rust, "")
        .render(app, Path::new(""), &config)
        .unwrap();
    assert!(dockerfile.contains(r#""--bin","api""#));
    assert!(dockerfile.contains("WORKDIR /app/subdir"));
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
        dockerfile.matches(r#"RUN --mount=type=cache,target=/root/.cache/go-build,id=tako-go-example ["go","build","-trimpath","-buildvcs=false""#).count(),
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
compile = true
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
    assert!(file.contains(r#""--outfile=/tako-bin/tako-app.aot","./entry file.ts""#));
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
fn compiled_bun_reuses_the_builder_image_for_the_runtime() {
    let root = TempDir::new().unwrap();
    let app = root.path().join("apps/web");
    fs::create_dir_all(&app).unwrap();
    fs::write(
        app.join("package.json"),
        r#"{"scripts":{"build":"build"}} "#,
    )
    .unwrap();
    let config =
        TakoToml::parse("compile=true\n[build]\ninclude=['migrations/input.txt']").unwrap();
    let mut recipe = recipe(BuildAdapter::Bun, "dist/server.mjs");
    recipe.bun_hook = Some("migrations/run.ts".into());
    recipe.assets.push("public".into());
    recipe.programs.insert("./worker".into());
    let render = || recipe.render(root.path(), Path::new("apps/web"), &config);
    assert!(render().unwrap_err().contains("lockfile"));
    fs::write(root.path().join("bun.lock"), "").unwrap();
    let file = render().unwrap();
    let (build, runtime) = file.split_once(" AS runtime\n").unwrap();
    let base = build
        .lines()
        .next()
        .unwrap()
        .strip_suffix(" AS build")
        .unwrap();
    assert!(base.starts_with("FROM oven/bun:1.5.0@sha256:"));
    assert_eq!(build.lines().last(), Some(base));
    assert_eq!(build.matches("bun install --frozen-lockfile").count(), 1);
    assert!(
        build.find(r#"["bun","run","build"]"#).unwrap() < build.find("startBunRelease").unwrap()
    );
    assert!(build.contains("dist/server.mjs"));
    assert!(build.contains("migrations/run.ts"));
    assert!(build.contains("migrations/input.txt"));
    assert!(build.contains("/out/worker"));
    assert_eq!(
        build
            .matches(r#"["bun","compile","--no-compile-runtime""#)
            .count(),
        1
    );
    assert!(!runtime.contains("COPY --from=build /usr/local/bin/bun"));
    assert!(build.contains("exec bun --aot-program-file"));
    assert!(runtime.contains("COPY --from=build /out/ /app/"));
    assert!(runtime.contains("COPY --from=build /tako-bin/ /usr/local/bin/"));
    assert!(runtime.contains("COPY --from=build /tako-public/ /tako-public/"));
    assert!(!runtime.contains("node_modules"));
    assert!(!runtime.contains("COPY --from=build /app/"));
    assert!(runtime.contains("TAKO_RELEASE_ROLE=http"));
    assert!(runtime.ends_with("CMD [\"/usr/local/bin/tako-app\"]\n"));
}

#[test]
fn compiled_bun_custom_bases_use_the_same_toolchain() {
    let root = TempDir::new().unwrap();
    for pin in ["1", "1.5", "1.5.0"] {
        let config = TakoToml::parse(&format!(
            "runtime='bun@{pin}'\ncompile=true\n[build]\ninstall=false\nbuilder_image='custom:build'\nruntime_image='custom:run'"
        )).unwrap();
        let file = recipe(BuildAdapter::Bun, "index.ts")
            .render(root.path(), Path::new(""), &config)
            .unwrap();
        let (build, release) = file.split_once("FROM custom:run AS runtime").unwrap();
        assert!(build.contains(r#"["bun","compile","--no-compile-runtime""#));
        assert_eq!(file.matches(" AS tako-bun-tools\n").count(), 1);
        assert!(release.contains(r#"["bun","--version"]"#));
        for stage in [build, release] {
            assert!(stage.contains("COPY --from=tako-bun-tools /tools/ /opt/tako/bun/"));
            assert!(stage.contains("ENV PATH=/opt/tako/bun/bin:"));
        }
    }
}

#[test]
fn custom_native_start_without_bun_roles_skips_compilation() {
    let root = TempDir::new().unwrap();
    let config =
        TakoToml::parse("runtime='bun'\ncompile=true\nstart=['./native']\n[build]\ninstall=false")
            .unwrap();
    let file = recipe(BuildAdapter::Bun, "")
        .render(root.path(), Path::new(""), &config)
        .unwrap();
    assert!(file.contains(r#"["cp","--parents","--","native","/out/"]"#));
    assert!(!file.contains("--no-compile-runtime"));
}

#[test]
fn bun_preserves_dependency_cache_without_skipping_implicit_native_builds() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("package.json"), r#"{"name":"addon"}"#).unwrap();
    fs::write(root.path().join("bun.lock"), "").unwrap();
    let render = || {
        recipe(BuildAdapter::Bun, "index.ts")
            .render(
                root.path(),
                Path::new(""),
                &TakoToml::parse("compile=true").unwrap(),
            )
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
        let config = TakoToml::parse(&format!("compile=true\nstart={start}")).unwrap();
        recipe.render(root.path(), Path::new(""), &config)
    };
    let file = render("['bun','run','http.ts','two words']").unwrap();
    assert!(file.contains("--outfile=/tako-bin/tako-app"));
    assert!(file.contains(r#""--outfile=/tako-bin/tako-http.aot","./http.ts""#));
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
    let config = TakoToml::parse("compile=true\napp_root='server'").unwrap();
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
        .find_map(|line| {
            line.strip_prefix(&rust::CARGO_RUN.replace("${TAKO_PACKAGE_CACHE}", "example"))
        })
        .unwrap();
    let args: Vec<String> = serde_json::from_str(step).unwrap();
    assert_eq!(&args[4..], &[output, "--bin", "web"]);
    assert!(!args[2].contains(output));
    assert!(args[2].contains(r#""/out/$entry""#));
}

fn image_install(file: &str) -> Vec<String> {
    let label = file
        .lines()
        .find_map(|line| line.strip_prefix("LABEL sh.tako.install='"))
        .unwrap()
        .strip_suffix('\'')
        .unwrap();
    assert!(!label.contains('\''));
    tako_core::container::image_install(
        &serde_json::json!({"Config":{"Labels":{"sh.tako.install":label}}}),
    )
    .unwrap()
}

#[test]
fn source_apps_install_only_at_activation_by_default() {
    for (runtime, lock, install) in [
        (
            BuildAdapter::Bun,
            "bun.lock",
            vec!["bun", "install", "--production", "--frozen-lockfile"],
        ),
        (
            BuildAdapter::Node,
            "package-lock.json",
            vec!["nub", "ci", "--prod"],
        ),
    ] {
        let root = TempDir::new().unwrap();
        let project = root.path().join("services/api");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("package.json"), "{}").unwrap();
        let config = TakoToml::default();
        let recipe = recipe(runtime, "main.ts");
        let render = || recipe.render(root.path(), Path::new("services/api"), &config);
        assert!(render().unwrap_err().contains("lockfile"));
        fs::write(project.join(lock), "").unwrap();
        let file = render().unwrap();
        assert_eq!(image_install(&file), install);
        let (build, release) = file.split_once(" AS runtime\n").unwrap();
        assert!(!build.contains("--compile"));
        assert!(!build.contains("--frozen-lockfile"));
        assert!(!build.contains("nub ci"));
        assert!(!file.contains("FROM tako-nub-tools AS build"));
        assert_eq!(
            file.contains("FROM tako-nub-tools AS runtime"),
            runtime == BuildAdapter::Node
        );
        assert!(build.contains(r#""/app/services/api","/out/services/api""#));
        assert!(release.contains("WORKDIR /app/services/api"));
        assert!(!build.contains("apt-get"));
        let expected = if runtime == BuildAdapter::Bun {
            vec!["bun", "--no-install", JS_ENTRY]
        } else {
            vec!["node", JS_ENTRY]
        };
        assert!(release.ends_with(&format!(
            "CMD {}\n",
            serde_json::to_string(&expected).unwrap()
        )));
    }
}

#[test]
fn pnpm_preserves_workspace_install_and_service_directory() {
    let root = TempDir::new().unwrap();
    let app = root.path().join("apps/web");
    fs::create_dir_all(&app).unwrap();
    fs::write(
        app.join("package.json"),
        r#"{"scripts":{"build":"pnpm run compile","compile":"echo compiled"}}"#,
    )
    .unwrap();
    fs::write(root.path().join("pnpm-lock.yaml"), "").unwrap();
    let recipe = recipe(BuildAdapter::Node, "server.mjs");
    let render = || recipe.render(root.path(), Path::new("apps/web"), &TakoToml::default());
    let unpinned = render().unwrap();
    assert!(unpinned.contains("nub ci"));
    assert!(!unpinned.contains("pnpm@"));
    fs::write(
        root.path().join("package.json"),
        r#"{"packageManager":"pnpm@10.34.10+sha512.abcd"}"#,
    )
    .unwrap();
    let file = render().unwrap();
    let (builder, runtime) = file.split_once(" AS runtime\n").unwrap();
    let pin = r#""--global","--no-audit","--no-fund","pnpm@10.34.10""#;
    assert!(builder.find(pin).unwrap() < builder.find("nub ci").unwrap());
    assert!(runtime.contains(pin));
    assert_eq!(file.matches(" AS tako-nub-tools\n").count(), 1);
    assert_eq!(file.matches("FROM tako-nub-tools AS ").count(), 2);
    assert!(file.contains("XDG_CACHE_HOME=/tako/cache/xdg"));
    assert!(file.contains("npm_config_store_dir=/tako/cache/pnpm"));
    assert!(file.contains(r#""stage","/app","nub ci""#));
    assert!(file.contains(r#"["nub","run","--node","build"]"#));
    assert!(file.contains("type=cache,target=/tako/cache"));
    assert!(file.contains(r#""/app","/out""#));
    assert!(file.contains("WORKDIR /app/apps/web"));
    assert_eq!(image_install(&file)[4..], ["/app", "nub", "ci", "--prod"]);
}

#[test]
fn nested_source_images_keep_declared_patch_files_from_workspace_configuration() {
    let root = TempDir::new().unwrap();
    let out = TempDir::new().unwrap();
    let app = root.path().join("apps/web");
    fs::create_dir_all(&app).unwrap();
    fs::write(app.join("package.json"), "{}").unwrap();
    fs::write(root.path().join("pnpm-lock.yaml"), "").unwrap();
    fs::write(
        root.path().join("package.json"),
        r#"{
            "packageManager": "pnpm@10.34.10",
            "patchedDependencies": {"a@1": "fixes/bun.patch"},
            "pnpm": {"patchedDependencies": {"b@1": "./fixes/legacy.patch"}}
        }"#,
    )
    .unwrap();
    fs::write(
        root.path().join("pnpm-workspace.yaml"),
        r#"patchedDependencies: { "foo@1.0.0": "fixes/custom patch.diff" }"#,
    )
    .unwrap();
    let patches = [
        "fixes/bun.patch",
        "fixes/legacy.patch",
        "fixes/custom patch.diff",
    ];
    fs::create_dir(root.path().join("fixes")).unwrap();
    for path in patches.into_iter().chain(["fixes/unrelated.patch"]) {
        fs::write(root.path().join(path), path).unwrap();
    }
    let file = recipe(BuildAdapter::Node, "server.mjs")
        .render(root.path(), Path::new("apps/web"), &TakoToml::default())
        .unwrap();
    let args = file
        .lines()
        .filter_map(|line| line.strip_prefix("RUN "))
        .filter(|line| line.starts_with('['))
        .map(|line| serde_json::from_str::<Vec<String>>(line).unwrap())
        .find(|args| {
            args.get(2)
                .is_some_and(|s| s == include_str!("workspace.ts"))
        })
        .unwrap();
    assert_eq!(
        &args[5..],
        [
            "fixes/bun.patch",
            "./fixes/legacy.patch",
            "fixes/custom patch.diff"
        ]
    );
    let result = std::process::Command::new(&args[0])
        .args(&args[1..3])
        .arg(root.path())
        .arg(out.path())
        .args(&args[5..])
        .current_dir(&app)
        .output();
    if matches!(&result, Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
        return;
    }
    let result = result.unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    for path in patches {
        assert_eq!(fs::read_to_string(out.path().join(path)).unwrap(), path);
    }
    assert!(!out.path().join("fixes/unrelated.patch").exists());
}

#[test]
fn install_overrides_and_setup_keep_literals_inside_their_stages() {
    let root = TempDir::new().unwrap();
    let config = TakoToml::parse(
        r#"
runtime = "node"
install = ["npm", "ci", "a 'quote' and $USER\nFROM scratch"]
[build]
builder_image = "build-base:24"
builder_setup = "echo builder"
runtime_image = "run-base:24"
runtime_setup = "echo runtime"
install = false
run = "echo building"
"#,
    )
    .unwrap();
    let file = recipe(BuildAdapter::Node, "main.js")
        .render(root.path(), Path::new(""), &config)
        .unwrap();
    let (build, release) = file.split_once("FROM run-base:24 AS runtime").unwrap();
    assert!(build.contains("FROM build-base:24 AS build"));
    assert!(build.find("echo builder").unwrap() < build.find("echo building").unwrap());
    assert!(!build.contains("echo runtime"));
    assert!(release.contains("echo runtime"));
    assert!(!build.contains("tako-nub-tools"));
    assert_eq!(
        file.lines()
            .filter(|line| line.starts_with("FROM "))
            .count(),
        3
    );
    assert_eq!(
        image_install(&file),
        ["npm", "ci", "a 'quote' and $USER\nFROM scratch"]
    );
    let disabled =
        TakoToml::parse("install=false\n[[build_stages]]\ninstall=false\nrun='echo hello'")
            .unwrap();
    let file = recipe(BuildAdapter::Bun, "main.ts")
        .render(root.path(), Path::new(""), &disabled)
        .unwrap();
    assert!(image_install(&file).is_empty());
}

#[test]
fn npm_build_stays_with_the_app_lockfile_inside_a_bun_workspace() {
    let root = TempDir::new().unwrap();
    let app = root.path().join("examples/web");
    fs::create_dir_all(&app).unwrap();
    fs::write(root.path().join("bun.lock"), "").unwrap();
    fs::write(
        root.path().join("package.json"),
        r#"{"private":true,"workspaces":["examples/*"]}"#,
    )
    .unwrap();
    fs::write(
        app.join("package.json"),
        r#"{"name":"web","scripts":{"build":"next build"}}"#,
    )
    .unwrap();
    fs::write(
        app.join("package-lock.json"),
        r#"{"name":"web","lockfileVersion":3,"packages":{"":{"name":"web"}}}"#,
    )
    .unwrap();
    let config = TakoToml::parse("runtime='node'\npreset='nextjs'").unwrap();
    let file = recipe(BuildAdapter::Node, ".next/tako-entry.mjs")
        .render(root.path(), Path::new("examples/web"), &config)
        .unwrap();
    let args = file
        .lines()
        .filter_map(|line| {
            line.strip_prefix(&javascript::CACHE_RUN.replace("${TAKO_PACKAGE_CACHE}", "example"))
        })
        .map(|line| serde_json::from_str::<Vec<String>>(line).unwrap())
        .find(|args| args.last().is_some_and(|arg| arg == "nub ci"))
        .unwrap();
    let install = file.find("nub ci").unwrap();
    assert!(file[..install].contains(
        r#"COPY ["examples/web/package.json","examples/web/package-lock.json","examples/web/"]"#
    ));
    assert!(!file[..install].contains("bun.lock"));
    assert!(file[install..].contains("COPY . /app/"));
    assert_eq!(args[4], "/app/examples/web");
    assert_eq!(args[5], "nub ci");
    // The parent Bun workspace hasn't been copied into the image at install time.
    assert!(!file[..install].contains("COPY . ."));
    assert!(image_install(&file).is_empty());
}

#[test]
fn nested_nub_install_uses_its_own_lockfile_with_lifecycle_scripts() {
    let root = TempDir::new().unwrap();
    let app = root.path().join("examples/web");
    fs::create_dir_all(&app).unwrap();
    let outer = r#"{"private":true,"version":"1.2.3","workspaces":["examples/*"]}"#;
    fs::write(root.path().join("package.json"), outer).unwrap();
    fs::write(root.path().join("bun.lock"), "not the app lockfile").unwrap();
    let inner = r#"{"name":"web","scripts":{"postinstall":"node setup.js","build":"echo build"}}"#;
    fs::write(app.join("package.json"), inner).unwrap();
    fs::write(
        app.join("setup.js"),
        "require('fs').writeFileSync('installed', require('../../package.json').version)",
    )
    .unwrap();
    fs::write(
        app.join("package-lock.json"),
        r#"{"name":"web","lockfileVersion":3,"packages":{"":{"name":"web"}}}"#,
    )
    .unwrap();
    let file = recipe(BuildAdapter::Node, "index.js")
        .render(root.path(), Path::new("examples/web"), &TakoToml::default())
        .unwrap();
    let script = include_str!("javascript/nested-install.ts");
    assert!(file.contains(&serde_json::to_string(script).unwrap()));
    assert_eq!(image_install(&file), ["nub", "ci", "--prod"]);
    // Exercise the actual runner when both tools are installed locally.
    if !std::process::Command::new("nub")
        .arg("--version")
        .output()
        .is_ok_and(|r| r.status.success())
    {
        return;
    }
    let result = std::process::Command::new("node")
        .args(["-e", script])
        .arg(&app)
        .current_dir(&app)
        .env("HOME", root.path())
        .env("XDG_CACHE_HOME", root.path().join(".cache"))
        .output()
        .unwrap();
    assert_eq!(
        fs::read_to_string(root.path().join("package.json")).unwrap(),
        outer
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(fs::read_to_string(app.join("package.json")).unwrap(), inner);
    assert_eq!(fs::read_to_string(app.join("installed")).unwrap(), "1.2.3");
}

#[test]
fn explicit_node_installs_keep_the_pinned_package_manager() {
    let root = TempDir::new().unwrap();
    fs::write(
        root.path().join("package.json"),
        r#"{"packageManager":"pnpm@10.34.10"}"#,
    )
    .unwrap();
    fs::write(root.path().join("pnpm-lock.yaml"), "").unwrap();
    let config = TakoToml::parse(
        r#"
        runtime = "node"
        install = ["pnpm","install","--prod","--frozen-lockfile"]
        [build]
        install = "pnpm install --frozen-lockfile"
        run = "pnpm run build"
    "#,
    )
    .unwrap();
    let file = recipe(BuildAdapter::Node, "index.js")
        .render(root.path(), Path::new(""), &config)
        .unwrap();
    assert!(!file.contains("tako-nub-tools"));
    assert_eq!(file.matches("pnpm@10.34.10").count(), 2);
    assert!(file.contains("pnpm install --frozen-lockfile"));
    assert_eq!(
        image_install(&file),
        ["pnpm", "install", "--prod", "--frozen-lockfile"]
    );
}

#[test]
fn next_build_traces_sdk_alongside_standalone_server() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("package-lock.json"), "").unwrap();
    fs::write(
        root.path().join("package.json"),
        r#"{"scripts":{"build":"next build"}}"#,
    )
    .unwrap();
    let config = TakoToml::parse("runtime='node'\npreset='nextjs'").unwrap();
    let file = recipe(BuildAdapter::Node, ".next/tako-entry.mjs")
        .render(root.path(), Path::new(""), &config)
        .unwrap();
    assert!(image_install(&file).is_empty());
    assert!(file.contains("nub ci"));
    assert!(file.contains("FROM tako-nub-tools AS build"));
    assert!(!file.contains("FROM tako-nub-tools AS runtime"));
    assert!(
        file.find(r#"["nub","run","--node","build"]"#).unwrap()
            < file.find("nodeFileTrace").unwrap()
    );
    assert!(file.contains(r#""/app","/out",".next/tako-entry.mjs"]"#));
    assert!(file.contains("node-server.mjs"));
    assert!(!file.contains("find . -name node_modules"));
}

#[cfg(target_os = "linux")]
#[test]
fn source_staging_prunes_generated_dependencies_at_every_depth() {
    let root = TempDir::new().unwrap();
    let out = TempDir::new().unwrap();
    fs::write(root.path().join("bun.lock"), "").unwrap();
    let recipe = recipe(BuildAdapter::Bun, "server.ts");
    let file = recipe
        .render(root.path(), Path::new(""), &TakoToml::default())
        .unwrap();
    let args = file
        .lines()
        .filter_map(|line| line.strip_prefix("RUN "))
        .map(|line| serde_json::from_str::<Vec<String>>(line).unwrap())
        .find(|args| {
            args.get(2)
                .is_some_and(|arg| arg.contains("Tako.generated.Dockerfile"))
        })
        .unwrap();
    for dir in ["node_modules", "packages/ui/node_modules", "dist"] {
        fs::create_dir_all(root.path().join(dir)).unwrap();
        fs::write(root.path().join(dir).join("generated.js"), "").unwrap();
    }
    let result = std::process::Command::new(&args[0])
        .args(&args[1..3])
        .arg(root.path())
        .arg(out.path())
        .current_dir(root.path())
        .status();
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        result => assert!(result.unwrap().success()),
    }
    assert!(!out.path().join("node_modules").exists());
    assert!(!out.path().join("packages/ui/node_modules").exists());
    assert!(out.path().join("dist/generated.js").exists());
    assert!(out.path().join("bun.lock").exists());
}

#[test]
fn ambiguous_workspace_requires_explicit_package_manager() {
    let root = TempDir::new().unwrap();
    for lock in ["bun.lock", "package-lock.json"] {
        fs::write(root.path().join(lock), "").unwrap();
    }
    let recipe = recipe(BuildAdapter::Node, "index.js");
    let render = || recipe.render(root.path(), Path::new(""), &TakoToml::default());
    assert!(
        render()
            .unwrap_err()
            .contains("Multiple JavaScript lockfiles")
    );
    fs::write(
        root.path().join("package.json"),
        r#"{"packageManager":"npm@11.9.0"}"#,
    )
    .unwrap();
    assert_eq!(image_install(&render().unwrap())[0], "nub");
}

#[test]
fn nonroot_installer_can_write_the_workspace_root_as_well_as_its_contents() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("package-lock.json"), "").unwrap();
    fs::create_dir_all(root.path().join("apps/web")).unwrap();
    let config =
        TakoToml::parse("runtime='node'\n[container_options]\nuser={uid=1000,gid=1001}").unwrap();
    let file = recipe(BuildAdapter::Node, "main.js")
        .render(root.path(), Path::new("apps/web"), &config)
        .unwrap();
    let (_, runtime) = file.split_once(" AS runtime\n").unwrap();
    assert!(runtime.contains(r#"RUN ["chown","1000:1001","/app"]"#));
    assert!(runtime.contains(
        "COPY --from=build --chown=1000:1001 /out/ /app/\nUSER 1000:1001\nWORKDIR /app/apps/web"
    ));
}

#[test]
fn next_workspace_respects_custom_dist_dir_and_tracing_root() {
    let root = TempDir::new().unwrap();
    let out = TempDir::new().unwrap();
    let project = "ui/apps/web";
    let app = root.path().join(project);
    for file in [
        "build/standalone/apps/web/server.js",
        "build/tako-entry.mjs",
        "build/static/chunk.js",
        "public/logo.png",
        "node_modules/tako.sh/index.mjs",
    ] {
        let path = app.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, file).unwrap();
    }
    // Keep this fixture independent of Next's own dependency tracing.
    let tracer = app.join("node_modules/next/dist/compiled/@vercel/nft.js");
    fs::create_dir_all(tracer.parent().unwrap()).unwrap();
    fs::write(
        tracer,
        "exports.nodeFileTrace = async () => ({ fileList: [] });",
    )
    .unwrap();
    fs::write(
        app.join("node_modules/tako.sh/package.json"),
        r#"{"main":"index.mjs"}"#,
    )
    .unwrap();
    let run = |relative: &str| {
        fs::write(
            app.join("build/required-server-files.json"),
            serde_json::json!({"relativeAppDir":relative}).to_string(),
        )
        .unwrap();
        std::process::Command::new("node")
            .args([
                "--input-type=module",
                "-e",
                include_str!("nextjs.ts"),
                JS_ENTRY,
            ])
            .arg(root.path())
            .arg(out.path())
            .arg("build/tako-entry.mjs")
            .current_dir(&app)
            .output()
    };
    match run("apps/web") {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        result => {
            let output = result.unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
    let standalone = out.path().join(project).join("build/standalone");
    assert!(standalone.join("server.js").is_file());
    assert!(standalone.join("apps/web/public/logo.png").is_file());
    assert!(standalone.join("apps/web/build/static/chunk.js").is_file());
    assert!(!run("../escape").unwrap().status.success());
}

#[test]
fn selected_runtime_is_available_before_setup_in_both_custom_stages() {
    let root = TempDir::new().unwrap();
    for (runtime, pin, provider, extra) in [
        (BuildAdapter::Bun, "1.3.9", "oven/bun:1.3.9", ""),
        (
            BuildAdapter::Node,
            "22.14.0",
            "node:22.14.0-bookworm-slim",
            "preset='nextjs'",
        ),
    ] {
        let config = TakoToml::parse(&format!(
            r#"
runtime = "{}@{pin}"
{extra}
install = false
[build]
install = false
builder_image = "company/builder:1"
runtime_image = "company/release:2"
builder_setup = "echo builder"
runtime_setup = "echo release"
"#,
            runtime.id()
        ))
        .unwrap();
        let file = recipe(runtime, "index.js")
            .render(root.path(), Path::new(""), &config)
            .unwrap();
        let (build, release) = file
            .split_once("FROM company/release:2 AS runtime")
            .unwrap();
        assert!(build.contains("FROM company/builder:1 AS build"));
        assert_eq!(
            file.matches(&format!("FROM {provider} AS tako-{}-tools", runtime.id()))
                .count(),
            1
        );
        for (stage, setup) in [(build, "echo builder"), (release, "echo release")] {
            assert!(stage.contains(&format!("COPY --from=tako-{}-tools ", runtime.id())));
            let path = format!("ENV PATH=/opt/tako/{}/bin:", runtime.id());
            assert!(stage.find(&path).unwrap() < stage.find(setup).unwrap());
        }
        assert!(image_install(&file).is_empty());
    }
}

#[test]
fn compiler_pins_do_not_install_tools_in_final_images() {
    let root = TempDir::new().unwrap();
    for (runtime, pin, provider) in [
        (BuildAdapter::Go, "1.25", "golang:1.25-bookworm"),
        (BuildAdapter::Rust, "1.92", "rust:1.92-bookworm"),
    ] {
        let config = TakoToml::parse(&format!(
            r#"
runtime = "{}@{pin}"
[build]
install = false
run = "echo compiling"
builder_image = "build-base:1"
runtime_image = "run-base:1"
"#,
            runtime.id()
        ))
        .unwrap();
        let file = recipe(runtime, "app")
            .render(root.path(), Path::new(""), &config)
            .unwrap();
        let (build, release) = file.split_once("FROM run-base:1 AS runtime").unwrap();
        assert!(build.contains(provider));
        assert!(!release.contains(provider));
        assert!(!release.contains("/opt/tako/"));
    }
}

#[test]
fn node_version_is_independent_of_bun_lockfile_and_base_image() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("bun.lock"), "").unwrap();
    let config =
        TakoToml::parse("runtime='node@22'\n[build]\nruntime_image='company/app:3'").unwrap();
    let file = recipe(BuildAdapter::Node, "server.js")
        .render(root.path(), Path::new(""), &config)
        .unwrap();
    assert!(file.contains("FROM node:22-bookworm-slim AS build"));
    let (_, release) = file.split_once("FROM company/app:3 AS runtime").unwrap();
    assert!(file.contains("FROM node:22-bookworm-slim AS tako-node-tools"));
    assert!(release.contains("COPY --from=tako-node-tools "));
    assert!(file.contains("FROM oven/bun:1.5.0@sha256:"));
    assert!(release.contains("COPY --from=tako-bun-tools "));
    assert_eq!(image_install(&file)[0], "bun");
}

#[test]
fn node_installs_before_source_only_with_self_contained_inputs() {
    for (lock, manager) in [
        ("package-lock.json", "npm@10.5.0"),
        ("npm-shrinkwrap.json", "npm@10.5.0"),
        ("pnpm-lock.yaml", "pnpm@10.34.10"),
    ] {
        let root = TempDir::new().unwrap();
        let manifest = root.path().join("package.json");
        let mut package =
            serde_json::json!({"packageManager": manager, "scripts":{"build":"echo ok"}});
        fs::write(&manifest, package.to_string()).unwrap();
        fs::write(root.path().join(lock), "{}").unwrap();
        let render = || {
            recipe(BuildAdapter::Node, "index.js")
                .render(root.path(), Path::new(""), &TakoToml::default())
                .unwrap()
        };
        let file = render();
        let install = file.find("nub ci").unwrap();
        assert!(file.find(&format!("COPY package.json {lock} ./")).unwrap() < install);
        assert!(install < file.find("COPY . .").unwrap());
        package["scripts"]["postinstall"] = "node setup.js".into();
        fs::write(&manifest, package.to_string()).unwrap();
        let file = render();
        assert!(file.find("COPY . .").unwrap() < file.find("nub ci").unwrap());
    }
}

#[test]
fn frozen_workspace_install_uses_member_manifests_before_source() {
    for (runtime, lock, contents, install) in [
        (
            BuildAdapter::Bun,
            "bun.lock",
            r#"{"packages":{"ui":["ui@workspace:packages/ui"]}}"#,
            "bun install --frozen-lockfile",
        ),
        (
            BuildAdapter::Node,
            "package-lock.json",
            r#"{"packages":{"node_modules/ui":{"link": true,"resolved":"packages/ui"}}}"#,
            "nub ci",
        ),
        (
            BuildAdapter::Node,
            "pnpm-lock.yaml",
            "lockfileVersion: '9.0'\nsettings:\n  excludeLinksFromLockfile: false\nimporters:\n  apps/web:\n    dependencies:\n      ui:\n        version: link:../../packages/ui",
            "nub ci",
        ),
    ] {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let yaml = lock == "pnpm-lock.yaml";
        let manifest = if yaml {
            fs::write(
                root.join("pnpm-workspace.yaml"),
                "packages: ['apps/*', 'packages/*']",
            )
            .unwrap();
            r#"{"packageManager":"pnpm@10.34.10"}"#
        } else if runtime == BuildAdapter::Bun {
            r#"{"workspaces":{"packages":["apps/*","packages/*"]}}"#
        } else {
            r#"{"workspaces":["apps/*","packages/*"]}"#
        };
        fs::write(root.join("package.json"), manifest).unwrap();
        fs::write(root.join(lock), contents).unwrap();
        for name in [
            "apps/web",
            "packages/ui",
            "packages/other",
            "fixtures/unused",
        ] {
            fs::create_dir_all(root.join(name)).unwrap();
            fs::write(root.join(name).join("package.json"), "{}").unwrap();
        }
        let version = if lock == "package-lock.json" {
            "*"
        } else {
            "workspace:*"
        };
        fs::write(
            root.join("apps/web/package.json"),
            serde_json::json!({
                "name":"web", "scripts":{"build":"echo building"}, "dependencies":{"ui":version}
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            root.join("fixtures/unused/package.json"),
            r#"{"scripts":{"prepare":"ignored"}}"#,
        )
        .unwrap();
        let render = || {
            recipe(runtime, "main.js")
                .render(root, Path::new("apps/web"), &TakoToml::default())
                .unwrap()
        };
        let file = render();
        let (before, after) = file.split_once(install).unwrap();
        let (manifests, build) = before.split_once(" AS build\n").unwrap();
        assert!(manifests.contains("FROM scratch AS tako-manifests"));
        assert!(manifests.contains(&format!("COPY package.json {lock} ")));
        assert!(build.contains("COPY --from=tako-manifests /inputs/ /app/"));
        assert_eq!(
            build
                .lines()
                .filter(|l| l.starts_with("COPY --from=tako-manifests "))
                .count(),
            1
        );
        assert_eq!(before.contains("pnpm-workspace.yaml"), yaml);
        assert!(!before.contains("COPY . "));
        assert!(!before.contains("fixtures/unused"));
        for name in ["apps/web", "packages/ui", "packages/other"] {
            assert!(manifests.contains(&format!(r#"COPY ["{name}/package.json","{name}/"]"#)));
        }
        assert!(after.contains("COPY . /app/"));
        fs::write(root.join("packages/ui/index.js"), "new source").unwrap();
        assert_eq!(file, render());
        fs::create_dir(root.join("packages/new")).unwrap();
        fs::write(root.join("packages/new/package.json"), "{}").unwrap();
        assert!(
            render()
                .split_once(install)
                .unwrap()
                .0
                .contains("packages/new/package.json")
        );

        for unsafe_member in [
            r#"{"scripts":{"prepare":"node build.js"}}"#,
            r#"{"dependencies":{"asset":"file:./assets"}}"#,
            r#"{"dependenciesMeta":{"ui":{"injected":true}}}"#,
            r#"{"bin":{"ui":"cli.js"}}"#,
        ] {
            fs::write(root.join("packages/ui/package.json"), unsafe_member).unwrap();
            let fallback = render();
            let before = fallback.split_once(install).unwrap().0;
            assert!(before.contains("COPY . ."));
            assert!(!before.contains("packages/ui/package.json"));
        }
        fs::write(root.join("packages/ui/package.json"), "{}").unwrap();
        fs::write(root.join(".dockerignore"), "packages/other/").unwrap();
        assert!(render().split_once(install).unwrap().0.contains("COPY . ."));
    }
}
