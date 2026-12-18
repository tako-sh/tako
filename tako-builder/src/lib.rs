//! A native, daemonless Linux image builder for Tako.
//!
//! The builder parses a Dockerfile, pulls base images directly from OCI
//! registries, executes RUN steps in Linux namespaces, writes content-addressed
//! layers, and exports OCI layouts, Docker archives or Tako release bundles.
//! It has no Docker, BuildKit or daemon dependency.

mod builder;
mod copy;
mod dockerfile;
mod dockerignore;
mod error;
mod exec;
mod layer;
mod output;
mod plan;
mod platform;
mod reference;
mod registry;
mod store;
mod tarwrite;
mod unpack;

pub use builder::{BuildOptions, BuiltImage, NamedBaseImage, NetworkMode, build, helper_main};
pub use error::{BuildError, Result, is_unsupported_feature_error};
pub use output::{export_docker_archive, export_oci_layout, export_tako_bundle};
pub use platform::Platform;
pub use reference::ImageRef;
pub use registry::push_images;
pub use store::{Layer, Store};
