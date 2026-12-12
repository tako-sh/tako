use super::*;
use std::fs;
use tempfile::TempDir;

fn recipe(runtime: BuildAdapter, main: &str) -> ImageRecipe {
    ImageRecipe {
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
    assert!(dockerfile.contains(r#""--release","--locked","--bin","admin""#));
    assert!(dockerfile.contains("COPY --from=build /out/ /app/"));
    assert!(dockerfile.ends_with("CMD [\"./app\"]\n"));
}

#[test]
fn go_builds_http_and_worker_in_linux_and_copies_assets_and_selected_files() {
    let root = TempDir::new().unwrap();
    fs::create_dir_all(root.path().join("cmd/worker")).unwrap();
    fs::write(root.path().join("cmd/worker/main.go"), "package main").unwrap();
    let config = TakoToml::parse("[build]\ninclude = ['private/**']").unwrap();
    let mut recipe = recipe(BuildAdapter::Go, "web");
    recipe.assets.push("dist".into());
    let dockerfile = recipe.render(root.path(), Path::new(""), &config).unwrap();
    assert!(dockerfile.contains(r#""-o","/out/web",".""#));
    assert!(dockerfile.contains(r#""/out/worker","./cmd/worker""#));
    assert!(dockerfile.contains("private/**"));
    assert!(dockerfile.contains("COPY --from=build /tako-public/"));
    assert!(!dockerfile.contains("CGO_ENABLED=0"));
    assert!(dockerfile.ends_with("CMD [\"./web\"]\n"));
}

#[test]
fn implicit_node_gyp_builds_copy_sources_before_install() {
    for (runtime, lock, install) in [
        (BuildAdapter::Node, "package-lock.json", "npm ci"),
        (
            BuildAdapter::Bun,
            "bun.lock",
            "bun install --frozen-lockfile",
        ),
    ] {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::write(root.join("package.json"), r#"{"name":"addon"}"#).unwrap();
        fs::write(root.join(lock), "").unwrap();
        let render = || {
            recipe(runtime, "index.js")
                .render(root, Path::new(""), &TakoToml::default())
                .unwrap()
        };
        let plain = render();
        assert!(plain.find(install).unwrap() < plain.find("COPY . .").unwrap());

        fs::write(root.join("binding.gyp"), r#"{"targets":[]}"#).unwrap();
        let native = render();
        assert!(!native.contains("COPY package.json"));
        assert!(native.find("COPY . .").unwrap() < native.find(install).unwrap());
    }
}

#[test]
fn javascript_installs_from_workspace_lock_and_uses_sdk_launcher() {
    for (runtime, lock, install) in [
        (
            BuildAdapter::Bun,
            "bun.lock",
            "bun install --frozen-lockfile",
        ),
        (BuildAdapter::Node, "package-lock.json", "npm ci"),
        (
            BuildAdapter::Node,
            "pnpm-lock.yaml",
            "pnpm install --frozen-lockfile",
        ),
        (
            BuildAdapter::Node,
            "yarn.lock",
            "yarn install --frozen-lockfile",
        ),
    ] {
        let root = TempDir::new().unwrap();
        let app = root.path().join("apps/web");
        fs::create_dir_all(&app).unwrap();
        fs::write(
            app.join("package.json"),
            r#"{"scripts":{"build":"echo build"}}"#,
        )
        .unwrap();
        let render = || {
            recipe(runtime, "dist/server.mjs").render(
                root.path(),
                Path::new("apps/web"),
                &TakoToml::default(),
            )
        };
        assert!(render().unwrap_err().contains("lockfile"));
        fs::write(root.path().join(lock), "").unwrap();
        let file = render().unwrap();
        assert!(file.contains(install));
        assert!(file.contains(r#""run","build""#));
        assert!(file.contains(&format!("./.tako-sdk/{}-server.mjs", runtime.id())));
        assert!(file.contains("ENV NODE_ENV=production"));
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
    assert!(file.ends_with("CMD [\"bun\",\"entry file.ts\",\"$VAR\"]\n"));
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
fn bun_production_install_skips_project_hooks_but_builds_trusted_dependencies() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let manifest = r#"{
        "name":"app",
        "scripts":{"postinstall":"test -f node_modules/dev/package.json"},
        "dependencies":{"native":"file:./native"},
        "devDependencies":{"dev":"file:./dev"},
        "trustedDependencies":["native"]
    }"#;
    fs::write(root.join("package.json"), manifest).unwrap();
    fs::create_dir(root.join("dev")).unwrap();
    fs::write(
        root.join("dev/package.json"),
        r#"{"name":"dev","version":"1.0.0"}"#,
    )
    .unwrap();
    fs::create_dir(root.join("native")).unwrap();
    fs::write(
        root.join("native/package.json"),
        r#"{"name":"native","version":"1.0.0","scripts":{"postinstall":"touch compiled"}}"#,
    )
    .unwrap();
    fs::write(root.join("bun.lock"), "").unwrap();
    let file = recipe(BuildAdapter::Bun, "index.ts")
        .render(root, Path::new(""), &TakoToml::default())
        .unwrap();
    let run = file
        .lines()
        .find(|line| line.contains("bun install --frozen-lockfile --production"))
        .unwrap();
    let args: Vec<String> = serde_json::from_str(run.strip_prefix("RUN ").unwrap()).unwrap();
    assert_eq!(args[0], "bun");
    assert_eq!(args[3], "/app");
    assert!(!run.contains("--ignore-scripts"));
    // Exercise the actual generated command where Bun is available. Everything
    // is local to the fixture, including both dependencies.
    fs::remove_file(root.join("bun.lock")).unwrap();
    let mut bun = std::process::Command::new("bun");
    bun.current_dir(root).args(["install", "--offline"]);
    let first = match bun.status() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        result => result.unwrap(),
    };
    assert!(first.success());
    assert!(
        std::process::Command::new("bun")
            .current_dir(root)
            .args(&args[1..3])
            .arg(root)
            .arg(&args[4])
            .status()
            .unwrap()
            .success()
    );
    assert!(!root.join("node_modules/dev").exists());
    assert!(root.join("node_modules/native/compiled").exists());
    assert_eq!(
        fs::read_to_string(root.join("package.json")).unwrap(),
        manifest
    );
}

#[cfg(unix)]
#[test]
fn nested_lockfile_preserves_only_linked_production_packages() {
    use std::os::unix::fs::symlink;

    let temp = TempDir::new().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let app = root.join("web");
    for dir in [
        "web/node_modules",
        "lib/node_modules/@org",
        "shared",
        "dev",
        "unrelated",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    fs::write(app.join("package-lock.json"), "{}").unwrap();
    fs::write(
        app.join("package.json"),
        r#"{"dependencies":{"local-lib":"file:../lib"},"devDependencies":{"tool":"file:../dev"}}"#,
    )
    .unwrap();
    for dir in ["lib", "shared", "dev", "unrelated"] {
        fs::write(root.join(dir).join("package.json"), "{}").unwrap();
    }
    // npm ci and npm prune leave only the production link. Its target may
    // itself link to another local package through a scoped package name.
    symlink("../../lib", app.join("node_modules/local-lib")).unwrap();
    symlink("../../../shared", root.join("lib/node_modules/@org/shared")).unwrap();
    let file = recipe(BuildAdapter::Node, "index.js")
        .render(&root, Path::new("web"), &TakoToml::default())
        .unwrap();
    let run = file
        .lines()
        .find(|line| line.starts_with("RUN ") && line.contains("/out/linked"))
        .unwrap();
    assert!(file.find("npm prune").unwrap() < file.find(run).unwrap());
    assert!(file.contains("COPY --from=build /out/linked/ /app/"));
    assert!(file.contains(r#"COPY --from=build ["/app/web/","/app/web/"]"#));
    let args: Vec<String> = serde_json::from_str(run.strip_prefix("RUN ").unwrap()).unwrap();
    assert_eq!(&args[3..], &["/app", "/app/web", "/out/linked"]);
    let out = temp.path().join("linked");
    let result = std::process::Command::new(&args[0])
        .args(&args[1..3])
        .arg(&root)
        .arg(&app)
        .arg(&out)
        .current_dir(&app)
        .status();
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        result => assert!(result.unwrap().success()),
    }
    assert!(out.join("lib/package.json").is_file());
    assert!(
        out.join("lib/node_modules/@org/shared/package.json")
            .is_file()
    );
    assert!(!out.join("unrelated").exists());
    assert!(!out.join("dev").exists());
}
