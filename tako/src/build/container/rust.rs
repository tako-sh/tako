use std::collections::BTreeSet;
use std::path::Path;

// Cache downloaded dependencies only. Build and install all selected
// binaries in one layer so the intermediate target directory is never saved.
pub(super) const CARGO_RUN: &str = concat!(
    "RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked ",
    "--mount=type=cache,target=/usr/local/cargo/git,sharing=locked",
);

pub(super) fn compile(file: &mut super::Dockerfile, names: &[String], executable: &str) {
    // The first --bin is the HTTP entry and may have a different output
    // path. Remaining --bin pairs keep their names for hooks and workers.
    const BUILD: &str = r#"entry=$1
shift
mkdir /cargo-output
trap 'rm -rf -- /cargo-output' EXIT
cargo build --release --locked --target-dir /cargo-output "$@"
install -D -- "/cargo-output/release/$2" "/out/$entry"
shift 2
while [ "$#" -gt 0 ]; do
    install -D -- "/cargo-output/release/$2" "/out/$2"
    shift 2
done"#;
    let mut args = vec!["sh", "-ec", BUILD, "tako-cargo", executable];
    for name in names {
        args.extend(["--bin", name.as_str()]);
    }
    file.exec(CARGO_RUN, &args);
}

/// Cargo metadata would require a Rust installation on the deploy client.
/// Resolve ordinary package targets here and let Cargo verify them in Linux.
pub(super) fn binary(context: &Path, app: &Path, main: &str) -> Result<String, String> {
    if !app
        .ancestors()
        .take_while(|p| p.starts_with(context))
        .any(|p| p.join("Cargo.lock").is_file())
    {
        return Err(
            "Rust images require a committed Cargo.lock in the package or workspace".into(),
        );
    }
    let manifest = std::fs::read_to_string(app.join("Cargo.toml"))
        .map_err(|e| format!("Read Cargo.toml: {e}"))?;
    let manifest: toml::Value =
        toml::from_str(&manifest).map_err(|e| format!("Parse Cargo.toml: {e}"))?;
    let package = manifest.get("package");
    let mut names = BTreeSet::new();
    for bin in manifest
        .get("bin")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        if let Some(name) = bin.get("name").and_then(|v| v.as_str()) {
            names.insert(name.to_owned());
        }
    }
    if package
        .and_then(|p| p.get("autobins"))
        .and_then(|v| v.as_bool())
        != Some(false)
    {
        if app.join("src/main.rs").is_file()
            && let Some(name) = package.and_then(|p| p.get("name")).and_then(|v| v.as_str())
        {
            names.insert(name.to_owned());
        }
        if let Ok(entries) = std::fs::read_dir(app.join("src/bin")) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "rs") || path.join("main.rs").is_file()
                {
                    names.insert(path.file_stem().unwrap().to_string_lossy().into_owned());
                }
            }
        }
    }
    let name = if !main.is_empty() {
        main
    } else if let Some(name) = package
        .and_then(|p| p.get("default-run"))
        .and_then(|v| v.as_str())
    {
        name
    } else if names.len() == 1 {
        names.first().unwrap()
    } else {
        return Err(
            "Set main to the Cargo binary name for this workspace or multi-binary package".into(),
        );
    };
    if name.starts_with('-')
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        || name.is_empty()
    {
        return Err("Rust main must be a Cargo binary name".into());
    }
    Ok(name.to_owned())
}
