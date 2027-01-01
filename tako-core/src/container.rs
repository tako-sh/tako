//! Container runtime settings shared by config, release artifacts, and the server.

use serde::{Deserialize, Serialize};

pub const TAKO_RELEASE_ROLE: &str = "TAKO_RELEASE_ROLE";

/// These stores are mounted for the installer alone. The application and
/// the SDK never need the cache to read the installed files.
pub const INSTALL_CACHE_MOUNT: &str = "/tako/cache";

pub const INSTALL_CACHE_ENV: [(&str, &str); 4] = [
    ("XDG_CACHE_HOME", "/tako/cache/xdg"),
    ("BUN_INSTALL_CACHE_DIR", "/tako/cache/bun"),
    ("npm_config_cache", "/tako/cache/npm"),
    ("npm_config_store_dir", "/tako/cache/pnpm"),
];

/// Keep the working directory and manager selection bound to the image
/// digest when promoting a previously published build.
pub fn image_install(inspect: &serde_json::Value) -> Result<Vec<String>, String> {
    let Some(label) = inspect.pointer("/Config/Labels/sh.tako.install") else {
        return Ok(vec![]);
    };
    let argv: Vec<String> = serde_json::from_str(label.as_str().unwrap_or_default())
        .map_err(|_| "Expected a JSON argument array in image label sh.tako.install")?;
    if argv.first().is_some_and(|s| s.trim().is_empty()) || argv.iter().any(|s| s.contains('\0')) {
        return Err("Invalid install command in image label sh.tako.install".into());
    }
    Ok(argv)
}

#[test]
fn image_install_keeps_literal_arguments_and_rejects_invalid_labels() {
    use serde_json::json;
    let image = |label: &str| json!({"Config":{"Labels":{"sh.tako.install":label}}});
    assert!(image_install(&json!({"Config":{}})).unwrap().is_empty());
    assert!(image_install(&image("[]")).unwrap().is_empty());
    assert_eq!(
        image_install(&image(r#"["npm","ci","a $b"]"#)).unwrap(),
        ["npm", "ci", "a $b"]
    );
    for invalid in ["npm ci", r#"[""]"#, r#"["cmd","a\u0000b"]"#, "null"] {
        assert!(image_install(&image(invalid)).is_err());
    }
}

/// Worker group launched with an entrypoint override in the release image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerWorker {
    pub command: Vec<String>,
    pub workers: u32,
    pub concurrency: u32,
}

/// Validate a standalone container image and return its registry name.
pub fn validate_registry_image(reference: &str) -> Result<&str, String> {
    let name = reference.strip_prefix("docker://").unwrap_or(reference);
    if name.is_empty()
        || name.starts_with(['-', '/', '.'])
        || name
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
        || name.contains("://")
    {
        return Err("Invalid container registry image reference".into());
    }
    Ok(name)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default, deny_unknown_fields)]
pub struct ContainerOptions {
    /// Arguments that replace the image command.
    pub command: Vec<String>,
    /// Program that replaces the image entrypoint.
    pub entrypoint: Option<String>,
    /// Port the app listens on inside the container.
    pub port: u16,
    /// Advertise this private TCP port instead of HTTP. The backend uses `port`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tcp_port: Option<u16>,
    /// Use the Tako SDK bootstrap and authenticated health contract.
    pub sdk: bool,
    /// HTTP health check path.
    pub health_path: String,
    /// HTTP Host header sent with health checks. Only for plain images (`sdk = false`).
    pub health_host: Option<String>,
    /// Explicit secret names to deliver as environment variables for plain images.
    pub secret_env: Vec<String>,
    /// The app's persistent data directory inside the container.
    pub data_dir: String,
    /// Map this container identity to the service user's host identity.
    /// Useful for images whose USER is non-root, without chowning shared data.
    pub user: Option<ContainerUser>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ContainerUser {
    pub uid: u32,
    pub gid: u32,
}

impl Default for ContainerOptions {
    fn default() -> Self {
        Self {
            command: Vec::new(),
            entrypoint: None,
            port: 3000,
            tcp_port: None,
            sdk: true,
            health_path: "/status".into(),
            health_host: None,
            secret_env: Vec::new(),
            data_dir: "/tako/data".to_string(),
            user: None,
        }
    }
}

impl ContainerOptions {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(port) = self.tcp_port
            && (port == 0
                || self.sdk
                || self.health_host.is_some()
                || self.health_path != "/status")
        {
            return Err("container_options.tcp_port requires a nonzero port, sdk = false and no HTTP health options".into());
        }
        validate_health_host(self.health_host.as_deref())?;
        if self.sdk && self.health_host.is_some() {
            return Err("SDK containers use Tako's internal health host".into());
        }
        if self
            .entrypoint
            .as_ref()
            .is_some_and(|value| value.trim().is_empty() || value.contains('\0'))
            || self.command.iter().any(|value| value.contains('\0'))
        {
            return Err("invalid container command or entrypoint".into());
        }
        if self.port == 0 {
            return Err("container_options.port must be between 1 and 65535".into());
        }
        if !self.health_path.starts_with('/')
            || self
                .health_path
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(
                "container_options.health_path must be an absolute HTTP path without whitespace"
                    .into(),
            );
        }
        if self.sdk && self.health_path != "/status" {
            return Err("SDK containers use the /status health endpoint".into());
        }
        for key in &self.secret_env {
            if key.is_empty()
                || key.starts_with("TAKO_")
                || matches!(key.as_str(), "HOST" | "PORT")
                || !key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            {
                return Err(format!("invalid container secret environment name '{key}'"));
            }
        }
        let path = std::path::Path::new(&self.data_dir);
        if !path.is_absolute()
            || path.parent().is_none()
            || self.data_dir.chars().any(|c| c == ',' || c.is_control())
            || path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err("container_options.data_dir must be an absolute non-root path without '..', commas, or control characters".to_string());
        }
        Ok(())
    }
}

pub fn validate_health_host(host: Option<&str>) -> Result<(), String> {
    if host.is_some_and(|host| {
        host.is_empty()
            || !host.is_ascii()
            || host
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || c == '/')
    }) {
        return Err(
            "health_host must be an HTTP host without a scheme, path, or whitespace".into(),
        );
    }
    Ok(())
}
