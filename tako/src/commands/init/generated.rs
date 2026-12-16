use std::path::Path;

use crate::build::{BuildAdapter, go, js};

pub(super) fn write_init_generated_file(
    project_dir: &Path,
    adapter: BuildAdapter,
    app_root: &str,
) -> Result<Option<&'static str>, Box<dyn std::error::Error>> {
    match adapter {
        BuildAdapter::Bun | BuildAdapter::Node => {
            if js::write_tako_declarations_for_adapter_and_app_root(project_dir, adapter, app_root)?
            {
                Ok(Some("tako.d.ts"))
            } else {
                Ok(None)
            }
        }
        BuildAdapter::Go => {
            if go::write_secret_accessors(project_dir)? {
                Ok(Some("tako_secrets.go"))
            } else {
                Ok(None)
            }
        }
        BuildAdapter::Rust | BuildAdapter::Unknown => Ok(None),
    }
}
