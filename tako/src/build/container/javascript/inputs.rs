//! Compute the inputs to a frozen install from the filtered build context.
//! The package manager still resolves the dependency graph.
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use ignore::overrides::OverrideBuilder;
use serde_json::Value;

use super::{Dockerfile, Manager, package, workdir};

pub(super) struct InstallInputs {
    root: String,
    files: Vec<&'static str>,
    members: BTreeSet<String>,
}

impl InstallInputs {
    pub(super) fn resolve(
        context: &Path,
        root: &Path,
        app: &Path,
        manager: Manager,
    ) -> Option<Self> {
        let manifest = package(root)?;
        if needs_source(root, &manifest) {
            return None;
        }
        let lock = match manager {
            Manager::Bun => "bun.lock",
            Manager::Npm if root.join("npm-shrinkwrap.json").is_file() => "npm-shrinkwrap.json",
            Manager::Npm => "package-lock.json",
            Manager::Pnpm => "pnpm-lock.yaml",
        };
        let mut files = vec!["package.json", lock];
        let yaml = root.join("pnpm-workspace.yaml");
        let workspace = if manager == Manager::Pnpm && yaml.exists() {
            let config: Value = serde_yaml_ng::from_slice(&fs::read(yaml).ok()?).ok()?;
            if [
                "patchedDependencies",
                "injectWorkspacePackages",
                "pnpmfile",
                "<<",
            ]
            .iter()
            .any(|key| config.get(key).is_some())
            {
                return None;
            }
            files.push("pnpm-workspace.yaml");
            Some(
                config
                    .get("packages")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!(["**"])),
            )
        } else {
            manifest
                .get("workspaces")
                .map(|w| w.get("packages").unwrap_or(w).clone())
        };
        // pnpm records workspace symlinks as link: and npm marks them with
        // "link": true. These links resolve once the full source is overlaid.
        let contents = fs::read_to_string(root.join(lock)).ok()?;
        // Match dependency protocols, not YAML keys such as
        // excludeLinksFromLockfile: in a standard pnpm lockfile.
        let protocol = |name: &str| {
            contents.match_indices(name).any(|(index, _)| {
                index == 0 || !contents.as_bytes()[index - 1].is_ascii_alphanumeric()
            })
        };
        if protocol("file:")
            || protocol("patch:")
            || contents.contains("patchedDependencies:")
            || (workspace.is_none()
                && (protocol("link:")
                    || protocol("workspace:")
                    || contents.contains("\"link\": true")))
        {
            return None;
        }
        let ignore =
            tako_builder::load_ignore(&context.join("Tako.generated.Dockerfile"), context).ok()?;
        let relative = root.strip_prefix(context).ok()?;
        if files
            .iter()
            .any(|name| ignore.excluded(&relative.join(name)))
        {
            return None;
        }
        let mut inputs = Self {
            root: relative.to_str()?.to_owned(),
            files,
            members: BTreeSet::new(),
        };
        let Some(patterns) = workspace else {
            return (root == app).then_some(inputs);
        };

        // A frozen install can validate siblings the service never imports.
        // Match declared package directories, including newly added members.
        let mut matcher = OverrideBuilder::new(root);
        for pattern in patterns.as_array()? {
            let pattern = pattern.as_str()?;
            let (prefix, pattern) = match pattern.strip_prefix('!') {
                Some(exclude) => ("!", exclude),
                None => ("", pattern),
            };
            let pattern = pattern.trim_start_matches("./").trim_end_matches('/');
            if pattern == "." {
                continue;
            }
            if pattern.starts_with('/')
                || pattern.contains(['\\', '(', ')', '[', ']', '?'])
                || pattern.split('/').any(|p| matches!(p, "" | "." | ".."))
            {
                return None;
            }
            matcher
                .add(&format!("{prefix}/{pattern}/package.json"))
                .ok()?;
        }
        let matcher = matcher.build().ok()?;
        if matcher.num_whitelists() == 0 {
            return None;
        }
        let mut includes_app = root == app;
        for entry in ignore::WalkBuilder::new(root)
            .standard_filters(false)
            .build()
        {
            let entry = entry.ok()?;
            let path = entry.path();
            if entry.file_name() != "package.json" || !matcher.matched(path, false).is_whitelist() {
                continue;
            }
            let dir = path.parent()?;
            if dir == root {
                continue;
            }
            if !entry.file_type()?.is_file()
                || ignore.excluded(path.strip_prefix(context).ok()?)
                || needs_source(dir, &package(dir)?)
            {
                return None;
            }
            let relative = dir.strip_prefix(context).ok()?;
            workdir(relative, None).ok()?;
            inputs.members.insert(relative.to_str()?.to_owned());
            includes_app |= dir == app;
        }
        // Bound the number of COPY layers in the manifest stage, including
        // on snapshotters that duplicate every preceding file per layer.
        (includes_app && inputs.members.len() <= 64).then_some(inputs)
    }

    pub(super) fn copy(&self, file: &mut Dockerfile) {
        if self.members.is_empty() {
            self.copy_files(file);
            return;
        }
        // A copying snapshotter duplicates the whole parent filesystem for
        // every COPY. Assemble the small manifest tree on scratch so only
        // one of those snapshots needs the toolchain.
        let mut manifests = Dockerfile::default();
        manifests.line("FROM scratch AS tako-manifests");
        manifests.line("WORKDIR /inputs");
        self.copy_files(&mut manifests);
        file.helper_stages.insert("manifests", manifests.body);
        file.line("COPY --from=tako-manifests /inputs/ /app/");
    }

    fn copy_files(&self, file: &mut Dockerfile) {
        if self.root.is_empty() {
            file.line(&format!("COPY {} ./", self.files.join(" ")));
        } else {
            let mut args: Vec<String> = self
                .files
                .iter()
                .map(|name| format!("{}/{name}", self.root))
                .collect();
            args.push(format!("{}/", self.root));
            file.exec("COPY", &args.iter().map(String::as_str).collect::<Vec<_>>());
        }
        for dir in &self.members {
            file.exec(
                "COPY",
                &[&format!("{dir}/package.json"), &format!("{dir}/")],
            );
        }
    }
}

fn needs_source(dir: &Path, manifest: &Value) -> bool {
    [
        "bunfig.toml",
        "binding.gyp",
        ".npmrc",
        ".pnpmfile.cjs",
        ".pnpmfile.mjs",
        "pnpmfile.cjs",
        "patches",
    ]
    .iter()
    .any(|name| dir.join(name).exists())
        // Managers can silently skip bin links if the target doesn't exist yet.
        || manifest.get("bin").is_some()
        || manifest["directories"].get("bin").is_some()
        || manifest.get("patchedDependencies").is_some()
        || manifest.get("pnpm").is_some()
        || manifest.get("dependenciesMeta").is_some()
        || [
            "prepare",
            "preinstall",
            "install",
            "postinstall",
            "prepublish",
            "postprepare",
            "preprepare",
            "pnpm:devPreinstall",
        ]
        .iter()
        .any(|key| manifest["scripts"].get(key).is_some())
        || [
            "dependencies",
            "devDependencies",
            "optionalDependencies",
            "peerDependencies",
        ]
        .iter()
        .filter_map(|key| manifest[*key].as_object())
        .flat_map(|deps| deps.values())
        .filter_map(Value::as_str)
        .any(|spec| {
            ["file:", "link:", "patch:", "./", "../", "/"]
                .iter()
                .any(|prefix| spec.starts_with(prefix))
        })
}
