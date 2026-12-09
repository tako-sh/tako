use std::path::Path;

use crate::build::{BuildAdapter, PresetGroup, go, js};

pub(super) fn write_init_generated_file(
    project_dir: &Path,
    adapter: BuildAdapter,
    app_root: &str,
) -> Result<Option<&'static str>, Box<dyn std::error::Error>> {
    match adapter.preset_group() {
        PresetGroup::Js => {
            if js::write_tako_declarations_for_adapter_and_app_root(project_dir, adapter, app_root)?
            {
                Ok(Some("tako.d.ts"))
            } else {
                Ok(None)
            }
        }
        PresetGroup::Go => {
            if go::write_secret_accessors(project_dir)? {
                Ok(Some("tako_secrets.go"))
            } else {
                Ok(None)
            }
        }
        PresetGroup::Unknown => Ok(None),
    }
}
