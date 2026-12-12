use std::collections::BTreeSet;
use std::path::Path;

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
