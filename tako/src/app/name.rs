use std::fs;
use std::path::Path;

use thiserror::Error;

/// Errors that can occur during app name resolution
#[derive(Debug, Error)]
pub enum AppNameError {
    #[error("Could not determine app name: {0}")]
    Resolution(String),

    #[error("App name validation failed: {0}")]
    Validation(String),
}

pub type Result<T> = std::result::Result<T, AppNameError>;

/// Require app name from tako.toml `name` field.
///
/// Returns an error if tako.toml is missing or has no `name`.
/// Use this for deploy and other server-facing commands where the name
/// must be explicitly set in config (not inferred from package.json or directory).
pub fn require_app_name_from_config<P: AsRef<Path>>(dir: P) -> Result<String> {
    require_app_name_from_config_path(dir.as_ref().join("tako.toml"))
}

/// Require app name from an explicit config file path.
pub fn require_app_name_from_config_path<P: AsRef<Path>>(config_path: P) -> Result<String> {
    match get_name_from_tako_toml_file(config_path.as_ref()) {
        Some(name) => validate_and_sanitize_app_name(&name),
        None => Err(AppNameError::Resolution(
            "tako.toml must have a `name` field. Run `tako init` to set it.".to_string(),
        )),
    }
}

/// Resolve app name from a project directory
///
/// Resolution order:
/// 1. tako.toml top-level `name` field
/// 2. package.json `name` field
/// 3. Directory name as fallback
pub fn resolve_app_name<P: AsRef<Path>>(dir: P) -> Result<String> {
    resolve_app_name_from_config_path(dir.as_ref().join("tako.toml"))
}

/// Resolve app name using an explicit config file path.
///
/// Resolution order:
/// 1. Config file top-level `name` field
/// 2. `package.json` in the config parent directory
/// 3. Config parent directory name as fallback
pub fn resolve_app_name_from_config_path<P: AsRef<Path>>(config_path: P) -> Result<String> {
    let config_path = config_path.as_ref();
    let project_dir = config_path.parent().ok_or_else(|| {
        AppNameError::Resolution("Could not determine app name from config path".to_string())
    })?;

    // 1. Check explicit config file.
    if let Some(name) = get_name_from_tako_toml_file(config_path) {
        return validate_and_sanitize_app_name(&name);
    }

    // 2. Check package.json
    if let Some(name) = get_name_from_package_json(project_dir) {
        return validate_and_sanitize_app_name(&name);
    }

    // 3. Fallback to directory name
    let dir_name = project_dir
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.to_string())
        .ok_or_else(|| {
            AppNameError::Resolution("Could not determine app name from directory".to_string())
        })?;

    validate_and_sanitize_app_name(&dir_name)
}

fn get_name_from_tako_toml_file<P: AsRef<Path>>(path: P) -> Option<String> {
    let content = fs::read_to_string(&path).ok()?;

    let toml: toml::Value = toml::from_str(&content).ok()?;
    toml.get("name")?.as_str().map(|s| s.to_string())
}

/// Get name from package.json
fn get_name_from_package_json<P: AsRef<Path>>(dir: P) -> Option<String> {
    let path = dir.as_ref().join("package.json");
    let content = fs::read_to_string(&path).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&content).ok()?;
    let name = parsed.get("name")?.as_str()?.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// Validate and sanitize app name
///
/// Rules:
/// - 1-63 characters
/// - Lowercase letters, numbers, and hyphens only
/// - Must start with a letter
/// - Cannot end with a hyphen
fn validate_and_sanitize_app_name(name: &str) -> Result<String> {
    // First sanitize
    let sanitized = sanitize_app_name(name);

    // Check the final label too, including names derived from directories.
    if tako_network::services::reserved_network_name(&sanitized) {
        return Err(AppNameError::Validation(
            "Project name 'broker' is reserved by Tako.".into(),
        ));
    }
    // Then validate
    if sanitized.is_empty() {
        return Err(AppNameError::Validation(
            "App name cannot be empty after sanitization".to_string(),
        ));
    }

    if sanitized.len() > 63 {
        return Err(AppNameError::Validation(
            "App name cannot exceed 63 characters".to_string(),
        ));
    }

    // Must start with lowercase letter
    if !sanitized
        .chars()
        .next()
        .map(|c| c.is_ascii_lowercase())
        .unwrap_or(false)
    {
        return Err(AppNameError::Validation(
            "App name must start with a lowercase letter".to_string(),
        ));
    }

    // Cannot end with hyphen
    if sanitized.ends_with('-') {
        return Err(AppNameError::Validation(
            "App name cannot end with a hyphen".to_string(),
        ));
    }

    Ok(sanitized)
}

/// Sanitize a string to be a valid app name
///
/// - Converts to lowercase
/// - Replaces underscores and dots with hyphens
/// - Removes invalid characters
/// - Collapses multiple hyphens
/// - Trims leading/trailing hyphens
fn sanitize_app_name(name: &str) -> String {
    let mut result = String::new();

    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            result.push(c.to_ascii_lowercase());
        } else if c == '_' || c == '.' || c == '-' {
            // Replace with hyphen, but avoid consecutive hyphens
            if !result.ends_with('-') {
                result.push('-');
            }
        }
        // Skip other characters
    }

    // Trim leading hyphens and numbers
    while result.starts_with('-') || result.starts_with(|c: char| c.is_ascii_digit()) {
        result.remove(0);
    }

    // Trim trailing hyphens
    while result.ends_with('-') {
        result.pop();
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    // ==================== Resolution Tests ====================

    #[test]
    fn test_resolve_from_package_json() {
        let temp_dir = TempDir::new().unwrap();
        fs::write(
            temp_dir.path().join("package.json"),
            r#"{"name":"bun-example"}"#,
        )
        .unwrap();
        let name = resolve_app_name(temp_dir.path()).unwrap();
        assert_eq!(name, "bun-example");
    }

    #[test]
    fn test_tako_toml_takes_priority_over_package_json() {
        let temp_dir = TempDir::new().unwrap();
        fs::write(temp_dir.path().join("tako.toml"), "name = \"tako-name\"\n").unwrap();
        fs::write(
            temp_dir.path().join("package.json"),
            r#"{"name":"pkg-name"}"#,
        )
        .unwrap();
        let name = resolve_app_name(temp_dir.path()).unwrap();
        assert_eq!(name, "tako-name");
    }

    #[test]
    fn test_resolve_from_tako_toml() {
        let temp_dir = TempDir::new().unwrap();

        let tako_toml = r#"
name = "my-app"
"#;
        fs::write(temp_dir.path().join("tako.toml"), tako_toml).unwrap();

        let name = resolve_app_name(temp_dir.path()).unwrap();
        assert_eq!(name, "my-app");
    }

    #[test]
    fn test_resolve_from_explicit_config_path() {
        let temp_dir = TempDir::new().unwrap();
        let config_dir = temp_dir.path().join("configs");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("preview.toml");

        fs::write(&config_path, "name = \"preview-app\"\n").unwrap();

        let name = resolve_app_name_from_config_path(&config_path).unwrap();
        assert_eq!(name, "preview-app");
    }

    #[test]
    fn test_require_app_name_from_config_path_uses_selected_file() {
        let temp_dir = TempDir::new().unwrap();
        let config_dir = temp_dir.path().join("configs");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("preview.toml");

        fs::write(&config_path, "name = \"preview-app\"\n").unwrap();

        let name = require_app_name_from_config_path(&config_path).unwrap();
        assert_eq!(name, "preview-app");
    }

    #[test]
    fn test_resolve_from_directory_name_when_tako_toml_name_is_missing() {
        let temp_dir = TempDir::new().unwrap();

        // No config files, should use directory name
        let name = resolve_app_name(temp_dir.path()).unwrap();

        // TempDir creates names like ".tmpXXXXX", which get sanitized
        assert!(!name.is_empty());
    }

    #[test]
    fn test_tako_toml_takes_priority() {
        let temp_dir = TempDir::new().unwrap();

        // Use tako.toml value directly.
        let tako_toml = r#"
name = "tako-name"
"#;
        fs::write(temp_dir.path().join("tako.toml"), tako_toml).unwrap();

        let name = resolve_app_name(temp_dir.path()).unwrap();
        assert_eq!(name, "tako-name");
    }

    #[test]
    fn test_resolve_prefers_tako_toml_over_directory_name() {
        let temp_dir = TempDir::new().unwrap();

        fs::write(
            temp_dir.path().join("tako.toml"),
            "name = \"config-name\"\n",
        )
        .unwrap();

        let name = resolve_app_name(temp_dir.path()).unwrap();
        assert_eq!(name, "config-name");
    }

    // ==================== Sanitization Tests ====================

    #[test]
    fn test_sanitize_lowercase() {
        assert_eq!(sanitize_app_name("MyApp"), "myapp");
        assert_eq!(sanitize_app_name("MY-APP"), "my-app");
    }

    #[test]
    fn test_sanitize_underscores_to_hyphens() {
        assert_eq!(sanitize_app_name("my_app"), "my-app");
        assert_eq!(sanitize_app_name("my__app"), "my-app"); // collapses
    }

    #[test]
    fn test_sanitize_dots_to_hyphens() {
        assert_eq!(sanitize_app_name("my.app"), "my-app");
    }

    #[test]
    fn test_sanitize_removes_invalid_chars() {
        assert_eq!(sanitize_app_name("my@app!"), "myapp");
        assert_eq!(sanitize_app_name("my app"), "myapp"); // spaces are removed
    }

    #[test]
    fn test_sanitize_collapses_hyphens() {
        assert_eq!(sanitize_app_name("my--app"), "my-app");
        assert_eq!(sanitize_app_name("my---app"), "my-app");
    }

    #[test]
    fn test_sanitize_trims_hyphens() {
        assert_eq!(sanitize_app_name("-my-app-"), "my-app");
        assert_eq!(sanitize_app_name("---my-app---"), "my-app");
    }

    #[test]
    fn test_sanitize_trims_leading_numbers() {
        assert_eq!(sanitize_app_name("123app"), "app");
        assert_eq!(sanitize_app_name("1-2-3-app"), "app");
    }

    #[test]
    fn test_sanitize_preserves_numbers_in_middle() {
        assert_eq!(sanitize_app_name("app123"), "app123");
        assert_eq!(sanitize_app_name("my-app-2"), "my-app-2");
    }

    // ==================== Validation Tests ====================

    #[test]
    fn test_validate_valid_names() {
        assert!(validate_and_sanitize_app_name("BROKER").is_err());
        assert!(validate_and_sanitize_app_name("broker-tool").is_ok());
        assert!(validate_and_sanitize_app_name("my-app").is_ok());
        assert!(validate_and_sanitize_app_name("api").is_ok());
        assert!(validate_and_sanitize_app_name("my-app-123").is_ok());
        assert!(validate_and_sanitize_app_name("a").is_ok());
    }

    #[test]
    fn test_validate_empty_after_sanitization() {
        // All invalid characters
        assert!(validate_and_sanitize_app_name("@#$%").is_err());
        // Only numbers and hyphens
        assert!(validate_and_sanitize_app_name("123-456").is_err());
    }

    #[test]
    fn test_validate_too_long() {
        let long_name = "a".repeat(64);
        assert!(validate_and_sanitize_app_name(&long_name).is_err());

        let ok_name = "a".repeat(63);
        assert!(validate_and_sanitize_app_name(&ok_name).is_ok());
    }

    #[test]
    fn test_validate_must_start_with_letter() {
        // After sanitization, leading numbers are stripped
        assert_eq!(validate_and_sanitize_app_name("123app").unwrap(), "app");
    }

    #[test]
    fn test_validate_cannot_end_with_hyphen() {
        // After sanitization, trailing hyphens are stripped
        assert_eq!(validate_and_sanitize_app_name("my-app-").unwrap(), "my-app");
    }
}
