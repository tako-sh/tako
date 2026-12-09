use serde::{Deserialize, Serialize};

/// Top-level runtime definition loaded from a TOML file.
/// The `id` is derived from the filename, not stored in the TOML.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeDef {
    #[serde(default)]
    pub id: String,
    pub language: String,

    #[serde(default)]
    pub entrypoint: EntrypointDef,

    #[serde(default)]
    pub preset: PresetDef,

    #[serde(default)]
    pub envs: EnvsDef,

    #[serde(default)]
    pub package_manager: PackageManagerDef,

    #[serde(default)]
    pub local_run: LocalRunDef,
}

/// Package manager definition embedded in a runtime definition.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PackageManagerDef {
    /// Binary/runtime package manager id (for example: "bun" or "npm").
    #[serde(default)]
    pub id: String,

    /// Optional display name (e.g. "Bun", "npm", "pnpm").
    #[serde(default)]
    pub name: Option<String>,

    /// Lockfile names associated with this runtime lane (e.g. ["bun.lockb", "bun.lock"]).
    #[serde(default)]
    pub lockfiles: Vec<String>,

    /// Command template to add a dependency. `{package}` is replaced.
    #[serde(default)]
    pub add: Option<String>,

    /// Development/build-time overrides.
    #[serde(default)]
    pub development: Option<PackageManagerDevDef>,
}

/// Development/build-time package manager overrides.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PackageManagerDevDef {
    /// Build-time dependency install script (shell). Includes dev dependencies.
    #[serde(default)]
    pub install: Option<String>,
}

/// Local script execution rules used by `tako run`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalRunDef {
    /// File-backed script rules, matched by extension.
    #[serde(default)]
    pub scripts: Vec<LocalScriptDef>,

    /// Optional inline script support.
    #[serde(default)]
    pub eval: Option<LocalEvalDef>,
}

/// A file-backed script rule.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalScriptDef {
    /// File extensions without a leading dot.
    #[serde(default)]
    pub extensions: Vec<String>,

    /// Command template. `{script}` is replaced with the script path.
    #[serde(default)]
    pub command: Vec<String>,
}

/// Inline script execution rule.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalEvalDef {
    /// Temporary script suffix, including the leading dot.
    #[serde(default)]
    pub temp_suffix: String,

    /// Command template. `{script}` is replaced with the temporary script path.
    #[serde(default)]
    pub command: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct EntrypointDef {
    #[serde(default)]
    pub candidates: Vec<String>,

    /// Generic manifest file to check for a main entrypoint.
    #[serde(default)]
    pub manifest: Option<ManifestMainDef>,
}

/// Describes a manifest file + field to read the main entrypoint from.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestMainDef {
    /// Manifest filename relative to project root (e.g. "package.json").
    pub file: String,
    /// Dot-separated field path within the manifest (e.g. "main").
    pub field: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PresetDef {
    #[serde(default)]
    pub main: Option<String>,

    #[serde(default)]
    pub dev: Vec<String>,

    /// File patterns to watch for changes during `tako dev`. When non-empty,
    /// Tako watches these patterns and restarts on change (for runtimes
    /// without built-in watch mode).
    #[serde(default)]
    pub watch: Vec<String>,

    /// Build command (shell script) run during `tako deploy`.
    #[serde(default)]
    pub build: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct EnvsDef {
    /// Per-environment default variables. Merged under user's tako.toml vars.
    /// Keys are environment names (e.g. "production", "development").
    #[serde(flatten)]
    pub environments: std::collections::HashMap<String, std::collections::HashMap<String, String>>,
}
