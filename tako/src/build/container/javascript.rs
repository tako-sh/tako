use super::{BuildAdapter, Dockerfile, ImageRecipe, TakoToml};
use std::path::Path;

pub(super) struct Manager {
    name: &'static str,
    pub(super) root: String,
}

fn package(app: &Path) -> Option<serde_json::Value> {
    let raw = std::fs::read_to_string(app.join("package.json")).ok()?;
    jsonc_parser::parse_to_serde_value(&raw, &Default::default())
        .ok()
        .flatten()
}

/// Source-free installation is safe for a standalone package without
/// workspace, local file, patch, or lifecycle script dependencies.
pub(super) fn dependency_layer(
    file: &mut Dockerfile,
    context: &Path,
    runtime: BuildAdapter,
) -> bool {
    let Some(package) = package(context) else {
        return false;
    };
    let lock = match runtime {
        BuildAdapter::Bun
            if context.join("bun.lock").is_file() && !context.join("bunfig.toml").is_file() =>
        {
            "bun.lock"
        }
        BuildAdapter::Node
            if context.join("package-lock.json").is_file()
                && !context.join("pnpm-lock.yaml").exists()
                && !context.join("yarn.lock").exists() =>
        {
            "package-lock.json"
        }
        _ => return false,
    };
    // A root binding.gyp implicitly runs node-gyp even without an install
    // script in package.json. It needs the native sources at install time.
    if context.join("binding.gyp").is_file()
        || package.get("workspaces").is_some()
        || package.get("patchedDependencies").is_some()
        || package.to_string().contains("file:")
        || package.to_string().contains("link:")
        || [
            "prepare",
            "preinstall",
            "install",
            "postinstall",
            "prepublish",
            "postprepare",
            "preprepare",
        ]
        .iter()
        .any(|key| package["scripts"].get(key).is_some())
    {
        return false;
    }
    file.line(&format!("COPY package.json {lock} ./"));
    true
}

pub(super) fn install(
    file: &mut Dockerfile,
    context: &Path,
    app: &Path,
    runtime: BuildAdapter,
) -> Result<Manager, String> {
    let locks = [
        ("bun.lock", "bun"),
        ("bun.lockb", "bun"),
        ("pnpm-lock.yaml", "pnpm"),
        ("yarn.lock", "yarn"),
        ("package-lock.json", "npm"),
        ("npm-shrinkwrap.json", "npm"),
    ];
    let (dir, name) = app
        .ancestors()
        .take_while(|dir| dir.starts_with(context))
        .find_map(|dir| {
            locks
                .iter()
                .find(|(lock, manager)| {
                    dir.join(lock).is_file()
                        && (*manager == "bun") == (runtime == BuildAdapter::Bun)
                })
                .map(|(_, manager)| (dir, *manager))
        })
        .ok_or_else(|| {
            format!(
                "Commit a {} lockfile or configure build.install for a reproducible image",
                if runtime == BuildAdapter::Bun {
                    "Bun"
                } else {
                    "Node.js package manager"
                }
            )
        })?;
    let root = super::workdir(dir.strip_prefix(context).unwrap(), None)?;
    let install = match name {
        "bun" => "bun install --frozen-lockfile",
        "pnpm" => "corepack enable && pnpm install --frozen-lockfile",
        "yarn" => "corepack enable && yarn install --frozen-lockfile",
        _ => "npm ci",
    };
    file.stage(&root, install);
    Ok(Manager { name, root })
}

// Run inside the build stage only. Project hooks already ran with dev tools;
// --ignore-scripts would also disable trusted native dependency builds.
const PRODUCTION_INSTALL: &str = r#"
const fs = require("node:fs");
const path = require("node:path");
const [, root, install] = process.argv;
const projects = new Set([process.cwd(), root]);
process.chdir(root);
if (process.versions.bun && fs.existsSync("bun.lock")) {
    const lock = Bun.JSONC.parse(fs.readFileSync("bun.lock", "utf8"));
    for (const dir of Object.keys(lock.workspaces ?? {})) projects.add(path.resolve(dir));
}
const originals = new Map();
try {
    for (const dir of projects) {
        const file = path.join(dir, "package.json");
        if (!fs.existsSync(file)) continue;
        const raw = fs.readFileSync(file, "utf8");
        const pkg = process.versions.bun ? Bun.JSONC.parse(raw) : JSON.parse(raw);
        if (!pkg.scripts) continue;
        originals.set(file, raw);
        delete pkg.scripts;
        fs.writeFileSync(file, JSON.stringify(pkg));
    }
    require("node:child_process").execFileSync("sh", ["-ec", install], {stdio: "inherit"});
} finally {
    for (const [file, raw] of originals) fs.writeFileSync(file, raw);
}"#;

pub(super) fn finish(
    file: &mut Dockerfile,
    recipe: &ImageRecipe,
    app: &Path,
    manager: Option<Manager>,
    default_build: bool,
    command: &mut Vec<String>,
    config: &TakoToml,
) -> Result<(), String> {
    let runtime = recipe.runtime.id();
    if default_build {
        let has_script = package(app).is_some_and(|json| json["scripts"]["build"].is_string());
        if has_script {
            let name = manager
                .as_ref()
                .map(|m| m.name)
                .unwrap_or(if runtime == "bun" { "bun" } else { "npm" });
            file.run(&[name, "run", "build"]);
        }
    }
    if let Some(Manager { name, root }) = manager {
        let reinstall = match name {
            "npm" => None,
            "bun" => Some(
                "find . -name node_modules -type d -prune -exec rm -rf -- {} + && bun install --frozen-lockfile --production",
            ),
            "pnpm" => Some("CI=true pnpm install --frozen-lockfile --prod"),
            "yarn" => Some(
                r#"case "$(yarn --version)" in
                1.*) yarn install --frozen-lockfile --production=true ;;
                *) yarn workspaces focus --all --production ;;
            esac"#,
            ),
            _ => unreachable!("unsupported package manager"),
        };
        if let Some(install) = reinstall {
            file.run(&[runtime, "-e", PRODUCTION_INSTALL, &root, install]);
        } else {
            file.stage(&root, "npm prune --omit=dev --no-save");
        }
    }
    let uses_sdk = config.container_options.sdk
        && (command.is_empty() || app.join(config.js_app_root()).join("workflows").is_dir());
    if uses_sdk {
        // Accommodate hoisted workspaces as well as an app-local SDK.
        file.run(&[
            "sh",
            "-ec",
            r#"dir=$PWD
while [ "$dir" != / ]; do
    if [ -d "$dir/node_modules/tako.sh/dist/entrypoints" ]; then
        ln -s "$dir/node_modules/tako.sh/dist/entrypoints" .tako-sdk
        exit 0
    fi
    dir=$(dirname "$dir")
done
echo 'Add tako.sh as a production dependency or configure start' >&2
exit 1"#,
        ]);
    }
    if runtime == "bun"
        && (config.release.is_some() || config.envs.values().any(|e| e.release.is_some()))
    {
        file.run(&["sh","-ec",r#"printf '%s\n' "$1" > .tako-release.mjs"#,"hook",
            r#"import {startBunRelease} from "tako.sh/bun-release";
import {pathToFileURL} from "node:url";
const [path] = process.argv.splice(2, 1);
await startBunRelease({ hook: () => import(pathToFileURL(path).href), workflows: [], networkHandlers: [] });"#]);
    }
    if command.is_empty() {
        let mut main = recipe.main.as_str();
        if !app.join(main).is_file()
            && app.join(config.js_app_root()).join("workflows").is_dir()
            && config.main.is_none()
            && config.preset.is_none()
        {
            main = ".tako-worker-app.mjs";
            file.run(&["sh", "-ec", "echo 'export default () => new Response(null, {status: 404})' > .tako-worker-app.mjs"]);
        }
        file.run(&["test", "-f", main]);
        command.push(runtime.into());
        if uses_sdk {
            command.push(format!("./.tako-sdk/{runtime}-server.mjs"));
        }
        command.push(main.to_owned());
    }
    Ok(())
}

/// A nested project can own its lockfile and still have links such as
/// node_modules/local-lib -> ../../lib. Follow the installed package graph
/// after pruning so dev-only links and unrelated workspace siblings stay out.
pub(super) fn stage_linked_packages(file: &mut Dockerfile, runtime: BuildAdapter, root: &str) {
    file.run(&[
        runtime.id(), "-e", r#"
const fs = require("node:fs");
const path = require("node:path");
const [, workspace, root, out] = process.argv;
fs.mkdirSync(out);
const packages = new Set([root]);
function scan(dir) {
    const modules = path.basename(dir) === "node_modules" ||
        (path.basename(dir).startsWith("@") && path.basename(path.dirname(dir)) === "node_modules");
    for (const entry of fs.readdirSync(dir, {withFileTypes: true})) {
        const file = path.join(dir, entry.name);
        if (entry.isDirectory()) scan(file);
        if (!modules || !entry.isSymbolicLink()) continue;
        const target = fs.realpathSync(file);
        if (target === root || target.startsWith(root + "/")) continue;
        if (!target.startsWith(workspace + "/") || root.startsWith(target + "/")) {
            throw new Error("Linked dependency must be a separate package inside the workspace: " + file);
        }
        if (fs.existsSync(path.join(target, "package.json"))) packages.add(target);
    }
}
for (const pkg of packages) {
    scan(pkg);
    if (pkg !== root) fs.cpSync(pkg, path.join(out, path.relative(workspace, pkg)),
        {recursive: true, verbatimSymlinks: true});
}"#,
        "/app", root, "/out/linked",
    ]);
}
