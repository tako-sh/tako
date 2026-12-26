//! Production image build recipes, runtime presets and code generation.

mod adapter;
pub(crate) mod cargo;
mod container;
mod executor;
pub mod go;
mod inputs;
pub mod js;
mod preset;
pub(crate) mod preset_cache;
mod safe_write;
pub mod schemas;
mod workdir;

pub use adapter::*;
pub(crate) use container::{BUN_APP, ImageRecipe};
pub use executor::*;
pub use inputs::*;
pub use preset::*;
pub use workdir::*;

/// Secret names for generated types across the environments loaded for this command.
/// A project without secrets has none;
/// secrets that cannot be read are an error, so generated types never claim
/// there are none.
pub(crate) fn secret_names(
    project_dir: &std::path::Path,
    config: Option<&crate::config::TakoToml>,
    environment: Option<&str>,
) -> std::io::Result<Vec<String>> {
    use crate::config::SecretsStore;
    let store = match (config, environment) {
        (Some(config), Some(env)) => SecretsStore::load_for_environment(project_dir, config, env),
        (Some(config), None) => SecretsStore::load_with_config(project_dir, config),
        (None, _) => SecretsStore::load_from_dir(project_dir),
    }
    .map_err(|error| std::io::Error::other(format!("Could not read secrets: {error}")))?;
    let mut names = store.all_secret_names();
    if let Some(project) = config.and_then(|c| c.name.as_deref()) {
        for values in store.environments.values() {
            names.extend(
                values
                    .bindings
                    .iter()
                    .filter(|(_, bindings)| bindings.services(project).is_some())
                    .map(|(name, _)| name.clone()),
            );
        }
    }
    names.sort();
    names.dedup();
    Ok(names)
}
