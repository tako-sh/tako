/// Built-in runtime defaults used by local commands and release builds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeDef {
    pub entrypoint: EntrypointDef,

    pub preset: PresetDef,

    /// Whether this runtime supports framework presets from the preset catalog.
    pub presets: bool,

    pub envs: EnvsDef,

    pub local_run: LocalRunDef,
}

/// Local script execution rules used by `tako run`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalRunDef {
    /// File-backed script rules, matched by extension.
    pub scripts: Vec<LocalScriptDef>,

    /// Optional inline script support.
    pub eval: Option<LocalEvalDef>,
}

/// A file-backed script rule.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalScriptDef {
    /// File extensions without a leading dot.
    pub extensions: Vec<String>,

    /// Command template. `{script}` is replaced with the script path.
    pub command: Vec<String>,
}

/// Inline script execution rule.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalEvalDef {
    /// Temporary script suffix, including the leading dot.
    pub temp_suffix: String,

    /// Command template. `{script}` is replaced with the temporary script path.
    pub command: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EntrypointDef {
    pub candidates: Vec<String>,

    /// Generic manifest file to check for a main entrypoint.
    pub manifest: Option<ManifestMainDef>,
}

/// Describes a manifest file + field to read the main entrypoint from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestMainDef {
    /// Manifest filename relative to project root (e.g. "package.json").
    pub file: String,
    /// Dot-separated field path within the manifest (e.g. "main").
    pub field: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PresetDef {
    pub main: Option<String>,

    pub dev: Vec<String>,

    /// File patterns to watch for changes during `tako dev`. When non-empty,
    /// Tako watches these patterns and restarts on change (for runtimes
    /// without built-in watch mode).
    pub watch: Vec<String>,

    /// Build command (shell script) run during `tako deploy`.
    pub build: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvsDef {
    /// Per-environment default variables. Merged under user's tako.toml vars.
    /// Keys are environment names (e.g. "production", "development").
    pub environments: std::collections::HashMap<String, std::collections::HashMap<String, String>>,
}
