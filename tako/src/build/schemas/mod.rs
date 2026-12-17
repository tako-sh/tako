//! Portable application schemas and native source generation.
mod golang;
mod model;
mod native;
mod resolve;
mod rust;
mod types;
mod typescript;

pub use model::{COMMENT, Manifest, Primitive};
pub use native::{generate_native, has_rust_schema_exporter, is_rust_native_project, native_root};
pub use resolve::{Resolved, resolve};
use std::{io, path::Path};

pub fn write_generated(path: &Path, content: &str) -> io::Result<bool> {
    let mut root = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    loop {
        match std::fs::symlink_metadata(&root) {
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let Some(parent) = root
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                else {
                    root = Path::new(".").to_path_buf();
                    break;
                };
                root = parent.to_path_buf();
            }
            Err(error) => return Err(error),
        }
    }
    write_generated_in(&root, path, content)
}

pub fn write_generated_in(root: &Path, path: &Path, content: &str) -> io::Result<bool> {
    super::safe_write::write_generated_in(root, path, content)
}

pub fn typescript(manifests: &[Manifest]) -> io::Result<String> {
    typescript::generate(manifests)
}
pub fn golang(manifests: &[Manifest], package: &str) -> io::Result<String> {
    golang::generate(manifests, package)
}
pub fn rust(manifests: &[Manifest]) -> io::Result<String> {
    rust::generate(manifests)
}

#[cfg(test)]
mod tests;
