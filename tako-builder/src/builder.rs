use std::collections::{BTreeMap, BTreeSet, HashMap};
#[cfg(target_os = "linux")]
use std::ffi::CString;
use std::fs::{self, File};
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tempfile::NamedTempFile;

use crate::copy;
use crate::dockerfile::{self, Instruction};
use crate::dockerignore::DockerIgnore as IgnoreRules;
use crate::exec::{self, MountSpec};
use crate::layer::{self, LinkTracker, TarBuilder};
use crate::plan::{BaseSpec, Plan, parse_arg};
use crate::platform::Platform;
use crate::registry::{BaseImage, RegistryClient};
use crate::store::{CacheKind, Layer, Store};
use crate::unpack::{self, IdMap2};
use crate::{BuildError, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NetworkMode {
    Default,
    None,
}

impl Default for NetworkMode {
    fn default() -> Self {
        Self::Default
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NamedBaseImage {
    pub config: Value,
    pub layers: Vec<Layer>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BuildOptions {
    pub context: PathBuf,
    /// Dockerfile path. Relative paths resolve against the build context.
    pub dockerfile: Option<PathBuf>,
    pub platform: Platform,
    pub target: Option<String>,
    pub build_args: BTreeMap<String, String>,
    pub no_cache: bool,
    /// Ignore cached tags and re-resolve base image references.
    pub pull: bool,
    pub network: NetworkMode,
    /// Override the builder store root.
    pub store: Option<PathBuf>,
    /// Extra image labels from the build front-end (Compose build.labels).
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Named local build contexts for COPY --from=<name> and RUN mounts.
    #[serde(default)]
    pub named_contexts: BTreeMap<String, PathBuf>,
    /// Image metadata for named contexts that refer to a built service image.
    #[serde(default)]
    pub named_context_bases: BTreeMap<String, NamedBaseImage>,
    /// Build secrets available to RUN --mount=type=secret,id=<id>.
    /// Values are host paths (not secret bytes) so helper requests stay clean.
    #[serde(default)]
    pub secrets: BTreeMap<String, PathBuf>,
    /// Capture RUN output to a temporary log and report its tail on failure.
    /// Used by Tako so build output does not corrupt its task tree UI.
    #[serde(default)]
    pub capture_output: bool,
    /// Per-RUN timeout in seconds; 0 disables the limit.
    #[serde(default = "default_run_timeout_secs")]
    pub run_timeout_secs: u64,
}

fn default_run_timeout_secs() -> u64 {
    1800
}

impl BuildOptions {
    pub fn new(context: impl Into<PathBuf>) -> Self {
        Self {
            context: context.into(),
            dockerfile: None,
            platform: Platform::default(),
            target: None,
            build_args: BTreeMap::new(),
            no_cache: false,
            pull: false,
            network: NetworkMode::Default,
            store: None,
            labels: BTreeMap::new(),
            named_contexts: BTreeMap::new(),
            named_context_bases: BTreeMap::new(),
            secrets: BTreeMap::new(),
            capture_output: false,
            run_timeout_secs: default_run_timeout_secs(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BuiltImage {
    pub store: Store,
    pub config_id: String,
    pub config: Value,
    pub config_bytes: Vec<u8>,
    pub layers: Vec<Layer>,
    pub platform: Platform,
}

impl BuiltImage {
    pub fn config_hex(&self) -> Result<&str> {
        Ok(self
            .config_id
            .strip_prefix("sha256:")
            .ok_or_else(|| BuildError::new("invalid config id"))?)
    }

    pub fn blob_path(&self, digest: &str) -> PathBuf {
        self.store.blob_path(digest)
    }

    /// Materialize this image's filesystem into an empty directory. Used for
    /// Compose service build contexts.
    pub fn materialize_rootfs(&self, destination: &Path) -> Result<()> {
        fs::create_dir_all(destination)?;
        let ids = IdMap2::detect();
        for layer in &self.layers {
            unpack::unpack_blob(&self.store, layer, destination, ids, false)?;
        }
        Ok(())
    }
}

fn build_store(opts: &BuildOptions) -> Result<Store> {
    match &opts.store {
        Some(root) => Store::new(root.clone()),
        None => Store::from_env(),
    }
}

pub async fn build(opts: BuildOptions) -> Result<BuiltImage> {
    // Hold a parent lease across the rootless helper's exit and the transfer
    // of its serialized image. File locks don't survive serialization.
    let store = build_store(&opts)?.begin_build()?;
    for base in opts.named_context_bases.values() {
        for layer in &base.layers {
            store.pin_blob(&layer.digest)?;
        }
    }
    let image = if should_wrap_in_unshare()
        && let Some(result) = build_via_unshare_helper(&opts, store.lease_name()).await
    {
        let mut image = result?;
        image.store = store;
        image
    } else {
        build_core(opts, store).await?
    };
    image.store.retain_output(&image.layers)?;
    Ok(image)
}

fn should_wrap_in_unshare() -> bool {
    cfg!(target_os = "linux") && unsafe { libc::geteuid() } != 0
}

fn helper_executable_candidates() -> Vec<PathBuf> {
    let current = std::env::current_exe().ok();
    let mut candidates = Vec::new();
    let mut add = |path: PathBuf| {
        if path.is_file() && !candidates.contains(&path) {
            candidates.push(path);
        }
    };
    if let Some(current) = &current {
        let mut dir = current.parent();
        while let Some(parent) = dir {
            for name in ["tako-builder", "tako"] {
                add(parent.join(name));
            }
            dir = parent.parent();
        }
    }
    if let Some(current) = current {
        add(current);
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            for name in ["tako-builder", "tako"] {
                add(dir.join(name));
            }
        }
    }
    candidates
}

async fn build_via_unshare_helper(opts: &BuildOptions, lease: &str) -> Option<Result<BuiltImage>> {
    use std::process::Command;
    let candidates = helper_executable_candidates();
    if candidates.is_empty() {
        return None;
    }
    let dir = tempfile::Builder::new()
        .prefix("tako-builder-helper-")
        .tempdir()
        .ok()?;
    let request_path = dir.path().join("request.json");
    let response_path = dir.path().join("response.json");
    let bytes = serde_json::to_vec(&(opts, lease)).ok()?;
    std::fs::write(&request_path, bytes).ok()?;
    for executable in candidates {
        let _ = std::fs::remove_file(&response_path);
        let mut command = Command::new("unshare");
        command
            .args([
                "--map-auto",
                "--map-root-user",
                "--mount",
                "--propagation",
                "private",
            ])
            .arg(&executable)
            .arg("__tako-builder-helper")
            .arg(&request_path)
            .arg(&response_path);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: pre_exec only performs an async-signal-safe prctl syscall.
            unsafe {
                command.pre_exec(|| {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let _ = command.status();
        if !response_path.is_file() {
            continue;
        }
        let response = std::fs::read(&response_path)
            .map_err(BuildError::from)
            .and_then(|bytes| {
                serde_json::from_slice(&bytes)
                    .map_err(|e| BuildError::new(format!("parse helper response: {e}")))
            });
        return Some(response.flatten());
    }
    None
}

/// Entry point for an internal helper process re-executed inside a user
/// namespace. The CLI mains call this before initializing their own runtime.
pub fn helper_main() -> ! {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("__tako-builder-helper")) {
        std::process::exit(2);
    }
    let request_path = match args.next() {
        Some(path) => PathBuf::from(path),
        None => std::process::exit(2),
    };
    let response_path = match args.next() {
        Some(path) => PathBuf::from(path),
        None => std::process::exit(2),
    };
    let response = (|| -> Result<BuiltImage> {
        let bytes =
            std::fs::read(&request_path).map_err(|e| format!("read helper request: {e}"))?;
        let (opts, lease): (BuildOptions, String) =
            serde_json::from_slice(&bytes).map_err(|e| format!("parse helper request: {e}"))?;
        let runtime = tokio::runtime::Runtime::new().map_err(|e| format!("start runtime: {e}"))?;
        let store = build_store(&opts)?.join_build(lease)?;
        store.retry_retired();
        runtime.block_on(build_core(opts, store))
    })();
    let exit = if response.is_ok() { 0 } else { 1 };
    if let Ok(bytes) = serde_json::to_vec(&response) {
        let _ = std::fs::write(response_path, bytes);
    }
    std::process::exit(exit);
}

async fn build_core(mut opts: BuildOptions, store: Store) -> Result<BuiltImage> {
    let context = fs::canonicalize(&opts.context).map_err(|e| {
        BuildError::new(format!(
            "open build context {}: {e}",
            opts.context.display()
        ))
    })?;
    if !context.is_dir() {
        return Err(BuildError::new("build context must be a directory"));
    }
    opts.context = context.clone();
    let dockerfile = match &opts.dockerfile {
        Some(path) if path.is_absolute() => path.clone(),
        Some(path) => context.join(path),
        None => context.join("Dockerfile"),
    };
    if !dockerfile.is_file() {
        return Err(BuildError::new(format!(
            "Dockerfile not found: {}",
            dockerfile.display()
        )));
    }
    let text = fs::read_to_string(&dockerfile)
        .map_err(|e| BuildError::new(format!("read Dockerfile {}: {e}", dockerfile.display())))?;
    let instructions = dockerfile::parse(&text)?;
    let plan = Plan::parse(instructions, &opts)?;

    crate::store::ensure_free_space(store.root(), "image builder cache")?;
    let mut bases: HashMap<String, BaseImage> = HashMap::new();
    let references = plan.all_registry_bases(&opts.named_contexts);
    if !references.is_empty() {
        let registry = RegistryClient::new(store.clone())?;
        for reference in references {
            let started = std::time::Instant::now();
            let kind = plan.base_kind(&reference);
            let base = registry
                .pull(&reference, plan.platform.clone(), opts.pull, kind)
                .await
                .map_err(|e| {
                    BuildError::new(format!("pull {}: {e}", reference.canonical_name()))
                })?;
            trace(format!(
                "pulled {} in {:?}",
                base.reference.canonical_name(),
                started.elapsed()
            ));
            bases.insert(base.reference.canonical_name(), base);
        }
    }
    let dockerfile_path = dockerfile.clone();
    tokio::task::spawn_blocking(move || {
        let handle = std::thread::Builder::new()
            .name("tako-builder".into())
            .spawn(move || run_build(opts, plan, store, context, dockerfile_path, bases))
            .map_err(|e| BuildError::new(format!("start image builder thread: {e}")))?;
        handle
            .join()
            .map_err(|_| BuildError::new("image builder thread panicked"))?
    })
    .await
    .map_err(|e| BuildError::new(format!("image builder task failed: {e}")))?
}

fn trace_enabled() -> bool {
    std::env::var("TAKO_BUILDER_TRACE").as_deref() == Ok("1")
}

fn trace(message: impl AsRef<str>) {
    if trace_enabled() {
        eprintln!("[trace] {}", message.as_ref());
    }
}

fn isolate_mount_namespace() -> bool {
    #[cfg(target_os = "linux")]
    {
        unsafe {
            if libc::unshare(libc::CLONE_NEWNS) != 0 {
                return false;
            }
            let root = c"/";
            let null_c = std::ptr::null::<libc::c_char>();
            let null_v = std::ptr::null::<libc::c_void>();
            if libc::mount(
                null_c,
                root.as_ptr(),
                null_c,
                libc::MS_REC | libc::MS_PRIVATE,
                null_v,
            ) != 0
            {
                return false;
            }
            true
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

fn load_context_ignore(context: &Path) -> Result<IgnoreRules> {
    let path = context.join(".dockerignore");
    if !path.is_file() {
        return Ok(IgnoreRules::default());
    }
    let text = fs::read_to_string(&path)
        .map_err(|e| BuildError::new(format!("read {}: {e}", path.display())))?;
    IgnoreRules::parse(&text)
}

/// Resolve the ignore rules used for COPY instructions in this build.
pub fn load_ignore(dockerfile: &Path, context: &Path) -> Result<IgnoreRules> {
    let mut specific = dockerfile.as_os_str().to_os_string();
    specific.push(".dockerignore");
    let specific = PathBuf::from(specific);
    let path = if specific.is_file() {
        Some(specific)
    } else {
        let fallback = context.join(".dockerignore");
        fallback.is_file().then_some(fallback)
    };
    let Some(path) = path else {
        return Ok(IgnoreRules::default());
    };
    let text = fs::read_to_string(&path)
        .map_err(|e| BuildError::new(format!("read {}: {e}", path.display())))?;
    IgnoreRules::parse(&text)
}

// A private extraction stays inside the build workspace. Only shared
// extractions can outlive the build, and must never be writable by a RUN.
enum ExtractedBase {
    Shared(PathBuf),
    Private(PathBuf),
}

impl ExtractedBase {
    fn path(&self) -> &Path {
        match self {
            Self::Shared(path) | Self::Private(path) => path,
        }
    }
}

struct StageTree {
    root: PathBuf,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    mount: Option<PathBuf>,
}

impl StageTree {
    fn plain(root: PathBuf) -> Self {
        Self { root, mount: None }
    }

    #[cfg(target_os = "linux")]
    fn overlay(base: &Path, lower: &Path) -> Result<Option<Self>> {
        let merged = base.join("merged");
        let upper = base.join("upper");
        let work = base.join("work");
        fs::create_dir_all(&merged)?;
        fs::create_dir_all(&upper)?;
        fs::create_dir_all(&work)?;
        if !mount_overlay(lower, &upper, &work, &merged) {
            return Ok(None);
        }
        Ok(Some(Self {
            mount: Some(merged.clone()),
            root: merged,
        }))
    }
}

impl Drop for StageTree {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(root) = &self.mount
            && let Ok(cpath) = CString::new(root.as_os_str().as_bytes())
        {
            unsafe {
                libc::umount2(cpath.as_ptr(), libc::MNT_DETACH);
            }
        }
    }
}

struct StageState {
    index: usize,
    base_count: usize,
    base_kind: CacheKind,
    layers: Vec<Layer>,
    config: Map<String, Value>,
    history: Vec<Value>,
    args: BTreeMap<String, String>,
    cmd_set: bool,
    onbuild: Vec<Instruction>,
    tree: Option<StageTree>,
}

impl StageState {
    fn ancestry(&self) -> Vec<&str> {
        self.layers.iter().map(|l| l.diff_id.as_str()).collect()
    }
}

struct Engine<'a> {
    opts: &'a BuildOptions,
    store: Store,
    workspace_path: PathBuf,
    context: PathBuf,
    ignore: IgnoreRules,
    ids: IdMap2,
    overlay: bool,
    bases: HashMap<String, BaseImage>,
    named_contexts: HashMap<String, PathBuf>,
}

fn run_build(
    opts: BuildOptions,
    plan: Plan,
    store: Store,
    context: PathBuf,
    dockerfile: PathBuf,
    bases: HashMap<String, BaseImage>,
) -> Result<BuiltImage> {
    let mount_ns = isolate_mount_namespace();
    let workspace = store.workdir()?;
    let ignore = load_ignore(&dockerfile, &context)?;
    let ids = IdMap2::detect();
    let mut named_contexts = HashMap::new();
    for (name, path) in &opts.named_contexts {
        if name.is_empty() || name.contains(['/', '\\', '=']) {
            return Err(BuildError::new(format!("invalid named context '{name}'")));
        }
        let canonical = fs::canonicalize(path).map_err(|e| {
            BuildError::new(format!("named context '{name}' at {}: {e}", path.display()))
        })?;
        if !canonical.is_dir() {
            return Err(BuildError::new(format!(
                "named context '{name}' at {} is not a directory",
                path.display()
            )));
        }
        named_contexts.insert(name.clone(), canonical);
    }
    let engine = Engine {
        opts: &opts,
        store,
        workspace_path: workspace.path().to_path_buf(),
        context,
        ignore,
        ids,
        overlay: mount_ns && cfg!(target_os = "linux"),
        bases,
        named_contexts,
    };
    let required = plan.required_stages()?;
    let mut stages: Vec<StageState> = Vec::new();
    for plan_stage in plan.stages.iter().take(plan.target + 1) {
        if !required.contains(&plan_stage.index) {
            stages.push(StageState {
                index: plan_stage.index,
                base_count: 0,
                base_kind: CacheKind::Application,
                layers: Vec::new(),
                config: Map::new(),
                history: Vec::new(),
                args: BTreeMap::new(),
                cmd_set: false,
                onbuild: Vec::new(),
                tree: None,
            });
            continue;
        }
        let mut stage = engine.initial_stage(plan_stage, &stages)?;
        if let BaseSpec::Registry(reference) = &plan_stage.base {
            stage.base_kind = plan.base_kind(reference);
        }
        let mut instructions = stage.onbuild.clone();
        instructions.extend(plan_stage.instructions.iter().cloned());
        for instruction in &instructions {
            let started = std::time::Instant::now();
            let result = engine.execute_instruction(&mut stage, instruction, &mut stages, &plan);
            if trace_enabled() {
                trace(format!(
                    "stage {} line {} {} took {:?}",
                    plan_stage.index,
                    instruction.line,
                    instruction.keyword,
                    started.elapsed()
                ));
            }
            result.map_err(|e| {
                if instruction.line == 0 {
                    e.context(format!(
                        "ONBUILD {}",
                        instruction.keyword.to_ascii_uppercase()
                    ))
                } else {
                    e.context(format!(
                        "Dockerfile line {}: {}",
                        instruction.line,
                        instruction.keyword.to_ascii_uppercase()
                    ))
                }
            })?;
        }
        stages.push(stage);
    }
    let target = stages
        .last_mut()
        .ok_or_else(|| BuildError::new("Dockerfile has no build stages"))?;
    if !opts.labels.is_empty() {
        let mut labels = target
            .config
            .get("Labels")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for (key, value) in &opts.labels {
            labels.insert(key.clone(), Value::String(value.clone()));
        }
        target.config.insert("Labels".into(), Value::Object(labels));
    }
    let diff_ids: Vec<String> = target.layers.iter().map(|l| l.diff_id.clone()).collect();
    let config = build_image_config(&opts.platform, &target.config, &target.history, &diff_ids)?;
    let config_bytes = serde_json::to_vec(&config).map_err(|e| BuildError::new(e.to_string()))?;
    let config_id = format!("sha256:{}", crate::store::sha256_hex(&config_bytes));
    let layers = target.layers.clone();
    let image = BuiltImage {
        store: engine.store.clone(),
        config_id,
        config,
        config_bytes,
        layers,
        platform: opts.platform,
    };
    drop(stages);
    drop(workspace);
    Ok(image)
}

fn take_onbuild(config: &mut Map<String, Value>) -> Result<Vec<Instruction>> {
    let Some(value) = config.remove("OnBuild") else {
        return Ok(Vec::new());
    };
    let items = match value {
        Value::Null => return Ok(Vec::new()),
        Value::Array(items) => items,
        _ => {
            return Err(BuildError::new(
                "invalid ONBUILD triggers in base image config",
            ));
        }
    };
    let mut triggers = Vec::new();
    for item in items {
        let text = item
            .as_str()
            .ok_or_else(|| BuildError::new("ONBUILD trigger must be a string"))?;
        let parsed = dockerfile::parse(text)?;
        if parsed.len() != 1 {
            return Err(BuildError::new(
                "ONBUILD trigger must contain one instruction",
            ));
        }
        let trigger = &parsed[0];
        if matches!(trigger.keyword.as_str(), "from" | "onbuild" | "maintainer") {
            return Err(BuildError::new(format!(
                "ONBUILD {} is not allowed",
                trigger.keyword.to_ascii_uppercase()
            )));
        }
        if !trigger.heredocs.is_empty() {
            return Err(BuildError::unsupported(
                "ONBUILD triggers cannot contain heredocs",
            ));
        }
        triggers.push(Instruction {
            line: 0,
            dependency_step: false,
            keyword: trigger.keyword.clone(),
            args: trigger.args.clone(),
            heredocs: Vec::new(),
        });
    }
    Ok(triggers)
}

fn parse_health_duration(raw: &str) -> Result<u64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(BuildError::new("empty HEALTHCHECK duration"));
    }
    let bytes = raw.as_bytes();
    let mut at = 0usize;
    let mut total = 0u64;
    while at < bytes.len() {
        let start = at;
        while at < bytes.len() && bytes[at].is_ascii_digit() {
            at += 1;
        }
        if at == start {
            return Err(BuildError::new(format!(
                "invalid HEALTHCHECK duration '{raw}'"
            )));
        }
        let value: u64 = std::str::from_utf8(&bytes[start..at])
            .ok()
            .and_then(|text| text.parse().ok())
            .ok_or_else(|| BuildError::new(format!("invalid HEALTHCHECK duration '{raw}'")))?;
        let unit_start = at;
        while at < bytes.len() && bytes[at].is_ascii_alphabetic() {
            at += 1;
        }
        let unit = std::str::from_utf8(&bytes[unit_start..at]).unwrap_or("");
        let multiplier = match unit {
            "ns" => 1u64,
            "us" | "µs" => 1_000,
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "m" => 60 * 1_000_000_000,
            "h" => 3600 * 1_000_000_000,
            _ => {
                return Err(BuildError::new(format!(
                    "invalid HEALTHCHECK duration unit in '{raw}'"
                )));
            }
        };
        total = total
            .checked_add(
                value
                    .checked_mul(multiplier)
                    .ok_or_else(|| BuildError::new("HEALTHCHECK duration overflow"))?,
            )
            .ok_or_else(|| BuildError::new("HEALTHCHECK duration overflow"))?;
    }
    Ok(total)
}
fn build_image_config(
    platform: &Platform,
    config: &Map<String, Value>,
    history: &[Value],
    diff_ids: &[String],
) -> Result<Value> {
    let mut root = Map::new();
    root.insert("architecture".into(), json!(platform.arch));
    root.insert("os".into(), json!("linux"));
    root.insert("config".into(), Value::Object(config.clone()));
    root.insert(
        "rootfs".into(),
        json!({"type": "layers", "diff_ids": diff_ids}),
    );
    if !history.is_empty() {
        root.insert("history".into(), Value::Array(history.to_vec()));
    }
    Ok(Value::Object(root))
}

impl<'a> Engine<'a> {
    fn initial_stage(
        &self,
        plan_stage: &crate::plan::StagePlan,
        stages: &[StageState],
    ) -> Result<StageState> {
        let mut state = StageState {
            index: plan_stage.index,
            base_count: 0,
            base_kind: CacheKind::Application,
            layers: Vec::new(),
            config: Map::new(),
            history: Vec::new(),
            args: BTreeMap::new(),
            cmd_set: false,
            onbuild: Vec::new(),
            tree: None,
        };
        match &plan_stage.base {
            BaseSpec::Scratch => {
                state.config.insert(
                    "Env".into(),
                    json!(["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"]),
                );
                state.config.insert("WorkingDir".into(), json!("/"));
            }
            BaseSpec::Stage(source) => {
                let previous = stages
                    .get(*source)
                    .ok_or_else(|| BuildError::new(format!("unknown parent stage {source}")))?;
                state.layers = previous.layers.clone();
                // Share only the original image. A FROM of a build stage can
                // include application files that change on every rebuild.
                state.base_count = previous.base_count;
                state.base_kind = previous.base_kind;
                state.config = previous.config.clone();
                state.history = previous.history.clone();
                state.args = previous.args.clone();
                state.onbuild = take_onbuild(&mut state.config)?;
            }
            BaseSpec::Registry(reference) => {
                let base = self.bases.get(&reference.canonical_name()).ok_or_else(|| {
                    BuildError::new(format!(
                        "base image {} was not prepared",
                        reference.canonical_name()
                    ))
                })?;
                let mut config = base
                    .config
                    .get("config")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                for legacy in [
                    "Image",
                    "Hostname",
                    "Domainname",
                    "AttachStdin",
                    "AttachStdout",
                    "AttachStderr",
                    "Tty",
                    "OpenStdin",
                    "StdinOnce",
                ] {
                    config.remove(legacy);
                }
                config.retain(|_, value| !value.is_null());
                state.onbuild = take_onbuild(&mut config)?;
                let history = base
                    .config
                    .get("history")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                state.layers = base.layers.clone();
                state.base_count = state.layers.len();
                state.config = config;
                state.history = history;
            }
            BaseSpec::NamedContext(name) => {
                let base = self.opts.named_context_bases.get(name).ok_or_else(|| {
                    BuildError::unsupported(format!(
                        "unsupported FROM named build context '{name}': image metadata is unavailable"
                    ))
                })?;
                let mut config = base
                    .config
                    .get("config")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                for legacy in [
                    "Image",
                    "Hostname",
                    "Domainname",
                    "AttachStdin",
                    "AttachStdout",
                    "AttachStderr",
                    "Tty",
                    "OpenStdin",
                    "StdinOnce",
                ] {
                    config.remove(legacy);
                }
                config.retain(|_, value| !value.is_null());
                state.onbuild = take_onbuild(&mut config)?;
                let history = base
                    .config
                    .get("history")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                state.layers = base.layers.clone();
                state.base_count = state.layers.len();
                state.config = config;
                state.history = history;
            }
        }
        Ok(state)
    }

    fn record_history(&self, stage: &mut StageState, keyword: &str, produced_layer: bool) {
        stage.history.push(json!({
            "created_by": format!("{} (tako-builder)", keyword.to_ascii_uppercase()),
            "empty_layer": !produced_layer,
        }));
    }

    fn env_vec(&self, stage: &StageState) -> Vec<String> {
        stage
            .config
            .get("Env")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn vars(&self, stage: &StageState) -> BTreeMap<String, String> {
        let mut vars = BTreeMap::new();
        for entry in self.env_vec(stage) {
            if let Some((key, value)) = entry.split_once('=') {
                vars.insert(key.to_string(), value.to_string());
            }
        }
        for (key, value) in &stage.args {
            vars.entry(key.clone()).or_insert_with(|| value.clone());
        }
        vars
    }

    fn workdir(&self, stage: &StageState) -> String {
        stage
            .config
            .get("WorkingDir")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("/")
            .to_string()
    }

    fn env_for_run(
        &self,
        stage: &StageState,
        run_user: Option<&exec::RunUser>,
        resolved: bool,
    ) -> Vec<String> {
        const PROXY_BUILD_ARGS: &[&str] = &[
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "FTP_PROXY",
            "NO_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "ftp_proxy",
            "no_proxy",
            "all_proxy",
        ];
        let mut env = self.env_vec(stage);
        let mut present: BTreeSet<String> = env
            .iter()
            .filter_map(|e| e.split_once('=').map(|(k, _)| k.to_string()))
            .collect();
        for (key, value) in &stage.args {
            if present.insert(key.clone()) {
                env.push(format!("{key}={value}"));
            }
        }
        for key in PROXY_BUILD_ARGS {
            if present.contains(*key) {
                continue;
            }
            if let Some(value) = self.opts.build_args.get(*key) {
                present.insert((*key).to_string());
                env.push(format!("{key}={value}"));
            }
        }
        if !present.contains("PATH") {
            env.push("PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into());
        }
        if !present.contains("HOME") {
            let home = if resolved {
                match run_user {
                    Some(user) => user
                        .home
                        .clone()
                        .or_else(|| (user.uid == 0).then(|| "/root".to_string()))
                        .unwrap_or_else(|| "/".to_string()),
                    None => "/root".to_string(),
                }
            } else {
                // Cache keys are computed before materializing the stage. The
                // passwd-derived home is covered by the layer ancestry in the
                // key, so a stable placeholder is sufficient here.
                let raw = stage
                    .config
                    .get("User")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim();
                let user_part = raw.split_once(':').map_or(raw, |(user, _)| user);
                let root = raw.is_empty()
                    || matches!(
                        raw,
                        "0" | "0:0" | "root" | "root:root" | "0:root" | "root:0"
                    )
                    || user_part == "root"
                    || user_part.parse::<u64>().ok() == Some(0);
                if root {
                    "/root".to_string()
                } else {
                    "__passwd_home__".to_string()
                }
            };
            env.push(format!("HOME={home}"));
        }
        env
    }

    fn execute_instruction(
        &self,
        stage: &mut StageState,
        instruction: &Instruction,
        stages: &mut [StageState],
        plan: &Plan,
    ) -> Result<()> {
        let keyword = instruction.keyword.as_str();
        match keyword {
            "arg" => {
                let vars = self.vars(stage);
                if let Some((name, value)) =
                    parse_arg(&instruction.args, &vars, self.opts, Some(&plan.global_args))?
                    && let Some(value) = value
                {
                    stage.args.insert(name, value);
                }
                Ok(())
            }
            "env" => {
                let vars = self.vars(stage);
                let pairs = parse_key_values(&instruction.args, &vars, true)?;
                let mut env = self.env_vec(stage);
                for (key, value) in pairs {
                    let prefix = format!("{key}=");
                    if let Some(existing) = env.iter_mut().find(|entry| entry.starts_with(&prefix))
                    {
                        *existing = format!("{key}={value}");
                    } else {
                        env.push(format!("{key}={value}"));
                    }
                }
                stage.config.insert(
                    "Env".into(),
                    Value::Array(env.into_iter().map(Value::String).collect()),
                );
                self.record_history(stage, keyword, false);
                Ok(())
            }
            "label" => {
                let vars = self.vars(stage);
                let pairs = parse_key_values(&instruction.args, &vars, true)?;
                let mut labels = stage
                    .config
                    .get("Labels")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                for (key, value) in pairs {
                    labels.insert(key, Value::String(value));
                }
                stage.config.insert("Labels".into(), Value::Object(labels));
                self.record_history(stage, keyword, false);
                Ok(())
            }
            "workdir" => self.exec_workdir(stage, instruction),
            "cmd" => {
                let argv = self.command_value(stage, &instruction.args, instruction.line)?;
                stage.config.insert("Cmd".into(), json!(argv));
                stage.cmd_set = true;
                self.record_history(stage, keyword, false);
                Ok(())
            }
            "entrypoint" => {
                let argv = self.command_value(stage, &instruction.args, instruction.line)?;
                stage.config.insert("Entrypoint".into(), json!(argv));
                if !stage.cmd_set {
                    stage.config.remove("Cmd");
                }
                self.record_history(stage, keyword, false);
                Ok(())
            }
            "shell" => {
                if !instruction.args.trim_start().starts_with('[') {
                    return Err(BuildError::new("SHELL requires a JSON array"));
                }
                let argv = dockerfile::parse_json_strings(&instruction.args, instruction.line)?;
                if argv.is_empty() {
                    return Err(BuildError::new("SHELL array cannot be empty"));
                }
                stage.config.insert("Shell".into(), json!(argv));
                self.record_history(stage, keyword, false);
                Ok(())
            }
            "user" => {
                let vars = self.vars(stage);
                let value = dockerfile::expand_value(&instruction.args, &vars)?;
                let value = value.trim();
                if value.is_empty() || value.split_whitespace().count() != 1 {
                    return Err(BuildError::new(
                        "USER requires one user or user:group value",
                    ));
                }
                stage.config.insert("User".into(), json!(value));
                self.record_history(stage, keyword, false);
                Ok(())
            }
            "stopsignal" => {
                let vars = self.vars(stage);
                let values = dockerfile::expand_words(&instruction.args, &vars)?;
                if values.len() != 1 || values[0].is_empty() {
                    return Err(BuildError::new("STOPSIGNAL requires one signal"));
                }
                stage.config.insert("StopSignal".into(), json!(values[0]));
                self.record_history(stage, keyword, false);
                Ok(())
            }
            "expose" => self.exec_expose(stage, instruction),
            "volume" => self.exec_volume(stage, instruction),
            "copy" => self.exec_copy(stage, instruction, stages, plan, false),
            "add" => self.exec_copy(stage, instruction, stages, plan, true),
            "run" => self.exec_run(stage, instruction, stages, plan),
            "healthcheck" => self.exec_healthcheck(stage, instruction),
            "onbuild" => self.exec_onbuild(stage, instruction),
            "maintainer" => {
                self.record_history(stage, keyword, false);
                Ok(())
            }
            other => Err(BuildError::new(format!(
                "unknown Dockerfile instruction '{}'",
                other.to_ascii_uppercase()
            ))),
        }
    }

    fn exec_onbuild(&self, stage: &mut StageState, instruction: &Instruction) -> Result<()> {
        let trigger = instruction.args.trim();
        let parsed = dockerfile::parse(trigger)?;
        if parsed.len() != 1 {
            return Err(BuildError::new("ONBUILD requires exactly one instruction"));
        }
        let trigger_instruction = &parsed[0];
        if !trigger_instruction.heredocs.is_empty() {
            return Err(BuildError::unsupported(
                "ONBUILD triggers cannot contain heredocs",
            ));
        }
        if matches!(
            trigger_instruction.keyword.as_str(),
            "from" | "onbuild" | "maintainer"
        ) {
            return Err(BuildError::new(format!(
                "ONBUILD {} is not allowed",
                trigger_instruction.keyword.to_ascii_uppercase()
            )));
        }
        let mut triggers = stage
            .config
            .get("OnBuild")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        triggers.push(Value::String(trigger.to_string()));
        stage
            .config
            .insert("OnBuild".into(), Value::Array(triggers));
        self.record_history(stage, "onbuild", false);
        Ok(())
    }

    fn exec_healthcheck(&self, stage: &mut StageState, instruction: &Instruction) -> Result<()> {
        let mut rest = instruction.args.trim();
        if rest.eq_ignore_ascii_case("NONE") {
            stage
                .config
                .insert("Healthcheck".into(), json!({"Test": ["NONE"]}));
            self.record_history(stage, "healthcheck", false);
            return Ok(());
        }
        let mut options = Map::new();
        while rest.starts_with("--") {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let token = &rest[..end];
            let (name, value) = token
                .split_once('=')
                .ok_or_else(|| BuildError::new(format!("invalid HEALTHCHECK option '{token}'")))?;
            let key = match name {
                "--interval" => "Interval",
                "--timeout" => "Timeout",
                "--start-period" => "StartPeriod",
                "--start-interval" => "StartInterval",
                "--retries" => "Retries",
                other => {
                    return Err(BuildError::new(format!(
                        "unknown HEALTHCHECK option '{other}'"
                    )));
                }
            };
            if options.contains_key(key) {
                return Err(BuildError::new(format!(
                    "duplicate HEALTHCHECK option '{name}'"
                )));
            }
            let value = if key == "Retries" {
                let retries: u64 = value.parse().map_err(|_| {
                    BuildError::new(format!("invalid HEALTHCHECK retries '{value}'"))
                })?;
                json!(retries)
            } else {
                json!(parse_health_duration(value)?)
            };
            options.insert(key.to_string(), value);
            rest = rest[end..].trim_start();
        }
        let cmd = rest
            .strip_prefix("CMD")
            .or_else(|| rest.strip_prefix("cmd"))
            .ok_or_else(|| BuildError::new("HEALTHCHECK requires CMD or NONE"))?;
        if !cmd.is_empty() && !cmd.starts_with(char::is_whitespace) {
            return Err(BuildError::new("HEALTHCHECK requires CMD or NONE"));
        }
        let cmd = cmd.trim();
        if cmd.is_empty() {
            return Err(BuildError::new("HEALTHCHECK CMD requires a command"));
        }
        let test = if cmd.starts_with('[') {
            let mut values = vec!["CMD".to_string()];
            values.extend(dockerfile::parse_json_strings(cmd, instruction.line)?);
            values
        } else {
            vec!["CMD-SHELL".to_string(), cmd.to_string()]
        };
        if test.len() < 2 {
            return Err(BuildError::new("HEALTHCHECK CMD requires a command"));
        }
        let mut health = options;
        health.insert("Test".into(), json!(test));
        stage
            .config
            .insert("Healthcheck".into(), Value::Object(health));
        self.record_history(stage, "healthcheck", false);
        Ok(())
    }
    fn command_value(&self, stage: &StageState, args: &str, line: usize) -> Result<Vec<String>> {
        let trimmed = args.trim();
        if trimmed.starts_with('[') {
            return dockerfile::parse_json_strings(trimmed, line);
        }
        let shell = stage
            .config
            .get("Shell")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .filter(|shell| !shell.is_empty())
            .unwrap_or_else(|| vec!["/bin/sh".into(), "-c".into()]);
        let mut argv = shell;
        argv.push(trimmed.to_string());
        Ok(argv)
    }

    fn exec_expose(&self, stage: &mut StageState, instruction: &Instruction) -> Result<()> {
        let vars = self.vars(stage);
        let values = dockerfile::expand_words(&instruction.args, &vars)?;
        if values.is_empty() {
            return Err(BuildError::new("EXPOSE requires a port"));
        }
        let mut ports = stage
            .config
            .get("ExposedPorts")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for value in values {
            let (port, proto) = match value.split_once('/') {
                Some((port, proto)) => (port, proto.to_ascii_lowercase()),
                None => (value.as_str(), "tcp".to_string()),
            };
            if !matches!(proto.as_str(), "tcp" | "udp" | "sctp") {
                return Err(BuildError::new(format!(
                    "invalid EXPOSE protocol '{proto}'"
                )));
            }
            let valid = match port.split_once('-') {
                Some((start, end)) => {
                    let start: u16 = start
                        .parse()
                        .map_err(|_| BuildError::new(format!("invalid EXPOSE port '{value}'")))?;
                    let end: u16 = end
                        .parse()
                        .map_err(|_| BuildError::new(format!("invalid EXPOSE port '{value}'")))?;
                    start > 0 && start <= end
                }
                None => {
                    let port: u16 = port
                        .parse()
                        .map_err(|_| BuildError::new(format!("invalid EXPOSE port '{value}'")))?;
                    port > 0
                }
            };
            if !valid {
                return Err(BuildError::new(format!("invalid EXPOSE port '{value}'")));
            }
            ports.insert(format!("{port}/{proto}"), json!({}));
        }
        stage
            .config
            .insert("ExposedPorts".into(), Value::Object(ports));
        self.record_history(stage, "expose", false);
        Ok(())
    }

    fn exec_volume(&self, stage: &mut StageState, instruction: &Instruction) -> Result<()> {
        let trimmed = instruction.args.trim();
        let values = if trimmed.starts_with('[') {
            dockerfile::parse_json_strings(trimmed, instruction.line)?
        } else {
            let vars = self.vars(stage);
            dockerfile::expand_words(&instruction.args, &vars)?
        };
        if values.is_empty() {
            return Err(BuildError::new("VOLUME requires a path"));
        }
        let mut volumes = stage
            .config
            .get("Volumes")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for value in values {
            if !value.starts_with('/') {
                return Err(BuildError::new(format!(
                    "VOLUME path must be absolute: '{value}'"
                )));
            }
            let path = exec::normalize_image_path(&value)?;
            volumes.insert(path, json!({}));
        }
        stage
            .config
            .insert("Volumes".into(), Value::Object(volumes));
        self.record_history(stage, "volume", false);
        Ok(())
    }

    fn filesystem_key(&self, stage: &StageState, input: Value) -> String {
        Store::json_cache_key(&json!([
            self.opts.platform.to_string(),
            self.ids.uids,
            self.ids.gids,
            stage.ancestry(),
            input,
        ]))
    }

    // A cached instruction can append its layer without unpacking any of
    // its ancestors. A later miss will materialize the full chain once.
    fn reuse_step(&self, stage: &mut StageState, key: &str, keyword: &str) -> Result<bool> {
        let Some(receipt) = self.store.read_step(key) else {
            return Ok(false);
        };
        let produced = receipt.is_some();
        if let Some(layer) = receipt {
            if !self.store.verify_blob(&layer) {
                if layer.digest_hex().is_ok() {
                    let _ = fs::remove_file(self.store.blob_path(&layer.digest));
                }
                return Ok(false);
            }
            self.append_layer(stage, layer, false, None)?;
        }
        self.record_history(stage, keyword, produced);
        Ok(true)
    }

    fn exec_workdir(&self, stage: &mut StageState, instruction: &Instruction) -> Result<()> {
        let vars = self.vars(stage);
        let words = dockerfile::expand_words(&instruction.args, &vars)?;
        if words.is_empty() {
            return Err(BuildError::new("WORKDIR requires a path"));
        }
        let raw = if words.len() == 1 {
            words[0].clone()
        } else {
            words.join(" ")
        };
        let cwd = self.workdir(stage);
        let path = exec::join_image_path(&cwd, &raw)?;
        let user_setting = stage
            .config
            .get("User")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let key = (!self.opts.no_cache && !stage.layers.is_empty())
            .then(|| self.filesystem_key(stage, json!(["workdir-v0", path, user_setting])));
        if let Some(key) = &key
            && self.reuse_step(stage, key, "workdir")?
        {
            stage.config.insert("WorkingDir".into(), json!(path));
            return Ok(());
        }
        self.materialize_stage(stage)?;
        let root = stage.tree.as_ref().expect("materialized").root.clone();
        let workdir_user = self.resolve_run_user_unmapped(stage, &user_setting)?;
        let (workdir_uid, workdir_gid) = workdir_user
            .as_ref()
            .map(|user| (u64::from(user.uid), u64::from(user.gid)))
            .unwrap_or((0, 0));
        let rel = path.trim_start_matches('/');
        let resolved_rel = if rel.is_empty() {
            String::new()
        } else {
            copy::resolve_path_below(&root, rel, true, true)?.unwrap_or_default()
        };
        let mut current = root.clone();
        let mut missing = false;
        let mut missing_rels = Vec::new();
        if !resolved_rel.is_empty() {
            for part in resolved_rel.split('/').filter(|part| !part.is_empty()) {
                current.push(part);
                let rel_so_far = current
                    .strip_prefix(&root)
                    .unwrap_or(&current)
                    .to_string_lossy()
                    .replace('\\', "/");
                if missing {
                    missing_rels.push(rel_so_far);
                    continue;
                }
                match fs::symlink_metadata(&current) {
                    Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
                    Ok(_) => {
                        return Err(BuildError::new(format!("{path} is not a directory")));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        missing = true;
                        missing_rels.push(rel_so_far);
                    }
                    Err(e) => {
                        return Err(BuildError::new(format!("inspect WORKDIR {path}: {e}")));
                    }
                }
            }
        }
        if !missing_rels.is_empty() {
            let temp = NamedTempFile::new_in(&self.workspace_path)?;
            let tar_path = temp.path().to_path_buf();
            let mut builder = TarBuilder::new(&tar_path)?;
            for rel_entry in &missing_rels {
                builder.writer().add_empty(&crate::tarwrite::Entry {
                    path: rel_entry.clone(),
                    kind: crate::tarwrite::EntryKind::Directory,
                    mode: 0o755,
                    uid: workdir_uid,
                    gid: workdir_gid,
                    mtime: 0,
                    ..Default::default()
                })?;
            }
            let diff_id = builder.finish()?;
            let layer = self.store.store_layer_from_tar(&tar_path, &diff_id)?;
            self.append_layer(stage, layer, false, Some(&tar_path))?;
            drop(temp);
        }
        let produced = !missing_rels.is_empty();
        if let Some(key) = &key {
            let layer = if produced { stage.layers.last() } else { None };
            self.store.write_step(key, layer, CacheKind::Application)?;
        }
        stage.config.insert("WorkingDir".into(), json!(path));
        self.record_history(stage, "workdir", produced);
        Ok(())
    }

    fn exec_copy(
        &self,
        stage: &mut StageState,
        instruction: &Instruction,
        stages: &mut [StageState],
        plan: &Plan,
        is_add: bool,
    ) -> Result<()> {
        let vars = self.vars(stage);
        let (flags, rest) = parse_copy_flags(&instruction.args, &vars, !is_add)?;
        let args = if rest.trim_start().starts_with('[') {
            dockerfile::parse_json_strings(rest.trim(), instruction.line)?
                .into_iter()
                .map(|arg| dockerfile::expand_heredoc(&arg, &vars))
                .collect::<Result<Vec<_>>>()?
        } else {
            dockerfile::expand_words(&rest, &vars)?
        };
        if args.len() < 2 {
            return Err(BuildError::new(if is_add {
                "ADD requires at least one source and a destination"
            } else {
                "COPY requires at least one source and a destination"
            }));
        }
        let sources = &args[..args.len() - 1];
        let dest_raw = &args[args.len() - 1];
        if is_add {
            for source in sources {
                if source.contains("://") || source.starts_with("git@") {
                    return Err(BuildError::unsupported(
                        "remote ADD sources are not supported",
                    ));
                }
            }
        }
        let cwd = self.workdir(stage);
        let joined = exec::join_image_path(&cwd, dest_raw)?;
        let mut as_dir = dest_raw.ends_with('/')
            || dest_raw == "."
            || dest_raw == "./"
            || joined == cwd
            || joined == "/";
        // Only an earlier stage has immutable source layers. Always walk
        // local and named contexts using their current ignore rules.
        let copy_key = if !self.opts.no_cache
            && instruction.heredocs.is_empty()
            && let Some(from) = &flags.from
            && let Ok(index) = plan.find_stage(from)
            && let Some(source) = stages.get(index)
        {
            Some(self.filesystem_key(
                stage,
                json!([
                    "copy-stage-v0",
                    source.ancestry(),
                    sources,
                    joined,
                    as_dir,
                    flags.chown,
                    flags.chmod,
                ]),
            ))
        } else {
            None
        };
        if let Some(key) = &copy_key
            && self.reuse_step(stage, key, "copy")?
        {
            return Ok(());
        }
        let base_rel = self.copy_destination(stage, &joined, &mut as_dir)?;
        let (source_root, preserve_owner, context_mode, source_ignore): (
            PathBuf,
            bool,
            bool,
            Option<IgnoreRules>,
        ) = if let Some(from) = &flags.from {
            if is_add {
                return Err(BuildError::new("ADD does not support --from"));
            }
            match plan.find_stage(from) {
                Ok(source_index) => {
                    if source_index >= stage.index {
                        return Err(BuildError::new(format!(
                            "COPY --from={from} must refer to an earlier build stage"
                        )));
                    }
                    self.materialize_stage(&mut stages[source_index])?;
                    let root = stages[source_index]
                        .tree
                        .as_ref()
                        .expect("materialized")
                        .root
                        .clone();
                    (root, true, false, None)
                }
                Err(stage_error) => {
                    if let Some(context) = self.named_contexts.get(from) {
                        let ignore = load_context_ignore(context)?;
                        (context.clone(), false, true, Some(ignore))
                    } else if let Ok(reference) = crate::reference::ImageRef::parse(from) {
                        let base = self.bases.get(&reference.canonical_name()).ok_or_else(|| {
                            BuildError::new(format!(
                                "COPY --from '{from}' refers to an image that was not prepared: {stage_error}"
                            ))
                        })?;
                        let root = self
                            .extracted_base(&base.layers, plan.base_kind(&reference))?
                            .path()
                            .to_owned();
                        (root, true, false, None)
                    } else {
                        return Err(BuildError::new(format!(
                            "invalid COPY --from '{from}': {stage_error}"
                        )));
                    }
                }
            }
        } else {
            (self.context.clone(), false, true, Some(self.ignore.clone()))
        };
        let owner = match &flags.chown {
            Some(raw) => Some(self.resolve_chown(stage, raw)?),
            None => None,
        };
        let modes = flags.chmod;
        let mut heredoc_temp: Option<tempfile::TempDir> = None;
        let mut copy_sources: Vec<(PathBuf, String, bool, Option<String>, String)> = Vec::new();
        let mut plain_sources = Vec::new();
        let mut used_heredocs = vec![false; instruction.heredocs.len()];
        for source in sources {
            let heredoc = instruction
                .heredocs
                .iter()
                .enumerate()
                .find(|(index, heredoc)| {
                    let unquoted: String = heredoc
                        .raw_token
                        .chars()
                        .filter(|c| !matches!(c, '\'' | '"'))
                        .collect();
                    !used_heredocs[*index] && (source == &heredoc.raw_token || source == &unquoted)
                });
            if let Some((index, heredoc)) = heredoc {
                used_heredocs[index] = true;
                if heredoc_temp.is_none() {
                    heredoc_temp = Some(tempfile::tempdir_in(&self.workspace_path)?);
                }
                let dir = heredoc_temp.as_ref().expect("heredoc workspace");
                let content = if heredoc.expand {
                    dockerfile::expand_heredoc(&heredoc.content, &vars)?
                } else {
                    heredoc.content.clone()
                };
                let mut name = heredoc.marker.clone();
                if dir.path().join(&name).exists() {
                    name = format!("{}-{}", index, name);
                }
                let path = dir.path().join(&name);
                fs::write(&path, content)?;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
                copy_sources.push((dir.path().to_path_buf(), name.clone(), true, None, name));
            } else {
                plain_sources.push(source.clone());
            }
        }
        if !plain_sources.is_empty() {
            for expanded in
                copy::expand_sources_for(&source_root, &plain_sources, flags.from.is_some())?
            {
                copy_sources.push((
                    source_root.clone(),
                    expanded.path,
                    false,
                    expanded.name,
                    expanded.logical,
                ));
            }
        }
        if copy_sources.len() > 1 && !as_dir {
            return Err(BuildError::new(
                "COPY with multiple sources requires a directory destination ending with '/'",
            ));
        }
        let mut file_sources = Vec::new();
        let mut archive_sources = Vec::new();
        if is_add && flags.from.is_none() {
            for item in copy_sources {
                let ignored = !item.2
                    && source_ignore
                        .as_ref()
                        .is_some_and(|rules| rules.excluded(Path::new(&item.1)));
                if !item.2 && !ignored && unpack::is_tar_archive(&item.0.join(&item.1))? {
                    archive_sources.push((item.0, item.1));
                } else {
                    file_sources.push(item);
                }
            }
        } else {
            file_sources = copy_sources;
        }
        let temp = NamedTempFile::new_in(&self.workspace_path)?;
        let tar_path = temp.path().to_path_buf();
        let mut builder = TarBuilder::new(&tar_path)?;
        let mut links = LinkTracker::new();
        let mut emitted = 0usize;
        let mut seen = BTreeMap::new();
        for (item_root, rel) in archive_sources.iter().rev() {
            let extract_dir = tempfile::tempdir_in(&self.workspace_path)?;
            fs::set_permissions(extract_dir.path(), fs::Permissions::from_mode(0o755))?;
            unpack::extract_archive(&item_root.join(rel), extract_dir.path(), self.ids)?;
            let mode = copy::CopyMode {
                owner,
                mode: modes,
                preserve_owner: true,
                ignore: None,
                context: false,
            };
            copy::emit_source(
                builder.writer(),
                &mut links,
                extract_dir.path(),
                "",
                "",
                &base_rel,
                &mode,
                self.ids,
                &mut emitted,
                &mut seen,
                0,
            )?;
        }
        for (item_root, rel, is_heredoc, source_name, logical_rel) in file_sources.iter().rev() {
            let source_path = if rel.is_empty() {
                item_root.clone()
            } else {
                item_root.join(rel)
            };
            let meta = fs::symlink_metadata(&source_path)
                .map_err(|e| BuildError::new(format!("inspect COPY source /{rel}: {e}")))?;
            let is_dir = meta.is_dir();
            let dest_rel = if is_dir || rel.is_empty() {
                base_rel.clone()
            } else if as_dir {
                let name = match source_name {
                    Some(name) => name.clone(),
                    None => copy::filename_of(rel)?.to_string(),
                };
                copy::join_dest(&base_rel, &name)?
            } else {
                if base_rel.is_empty() {
                    return Err(BuildError::new(
                        "a file cannot be copied directly to the image root",
                    ));
                }
                base_rel.clone()
            };
            if !dest_rel.is_empty() {
                copy::validate_image_dest(&dest_rel)?;
            } else if !is_dir {
                return Err(BuildError::new("destination path is empty"));
            }
            let mode = copy::CopyMode {
                owner,
                mode: modes,
                preserve_owner: preserve_owner && !is_heredoc,
                ignore: if *is_heredoc {
                    None
                } else {
                    source_ignore.clone()
                },
                context: context_mode && !is_heredoc,
            };
            copy::emit_source(
                builder.writer(),
                &mut links,
                item_root,
                rel,
                logical_rel,
                &dest_rel,
                &mode,
                self.ids,
                &mut emitted,
                &mut seen,
                0,
            )?;
        }
        drop(heredoc_temp);
        if emitted == 0 {
            return Err(BuildError::new(
                "COPY failed: no source files were copied (sources may be excluded by .dockerignore)",
            ));
        }
        let diff_id = builder.finish()?;
        // A new tar can conflict with existing paths even if the COPY
        // destination hasn't changed. Only defer a previously validated merge.
        let validation = (!self.opts.no_cache && stage.base_count > 0 && copy_key.is_none())
            .then(|| self.filesystem_key(stage, json!(["copy-merge-v0", diff_id])));
        let validated = validation
            .as_ref()
            .is_some_and(|key| self.store.read_step(key) == Some(None));
        if !validated {
            self.materialize_stage(stage)?;
        }
        let layer = self.store.store_layer_from_tar(&tar_path, &diff_id)?;
        self.append_layer(stage, layer, false, Some(&tar_path))?;
        if let Some(key) = &copy_key {
            self.store
                .write_step(key, stage.layers.last(), CacheKind::Application)?;
        } else if !validated && let Some(key) = &validation {
            self.store.write_step(key, None, CacheKind::Application)?;
        }
        drop(temp);
        self.record_history(stage, if is_add { "add" } else { "copy" }, true);
        Ok(())
    }

    fn copy_destination(
        &self,
        stage: &mut StageState,
        joined: &str,
        as_dir: &mut bool,
    ) -> Result<String> {
        // An empty receipt certifies that this exact parent tree needed no
        // symlink resolution or implicit directory adjustment. It says
        // nothing about the source, which is still read on every build.
        let key = (!self.opts.no_cache && stage.base_count > 0)
            .then(|| self.filesystem_key(stage, json!(["copy-dest-v0", joined, *as_dir])));
        let rel = joined.trim_start_matches('/');
        if let Some(key) = &key
            && self.store.read_step(key) == Some(None)
        {
            return Ok(rel.to_owned());
        }
        self.materialize_stage(stage)?;
        let root = &stage.tree.as_ref().expect("materialized").root;
        let resolved = copy::resolve_path_below(root, rel, true, true)?.unwrap_or_default();
        let was_dir = *as_dir;
        match fs::symlink_metadata(root.join(&resolved)) {
            Ok(meta) if meta.is_dir() => *as_dir = true,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        if let Some(key) = &key
            && was_dir == *as_dir
            && resolved == rel
        {
            self.store.write_step(key, None, CacheKind::Application)?;
        }
        Ok(resolved)
    }

    fn resolve_chown(&self, stage: &mut StageState, raw: &str) -> Result<(u64, u64)> {
        let (user, group) = match raw.split_once(':') {
            Some((user, group)) => (user, Some(group)),
            None => (raw, None),
        };
        let numeric = |value: &str| -> Option<u64> {
            if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
                value.parse::<u64>().ok().filter(|n| *n <= 4_294_967_294)
            } else {
                None
            }
        };
        let user_id = numeric(user);
        let group_id = group.and_then(numeric);
        if group == Some("") {
            return Err(BuildError::new("empty group in --chown"));
        }
        if let Some(uid) = user_id {
            let gid = match group {
                Some(group) => match group_id {
                    Some(gid) => gid,
                    None if group == "root" => 0,
                    None => {
                        self.materialize_stage(stage)?;
                        let root = stage.tree.as_ref().expect("materialized").root.clone();
                        lookup_group(&root, group)?.ok_or_else(|| {
                            BuildError::new(format!("unknown group '{group}' in --chown"))
                        })?
                    }
                },
                None => uid,
            };
            return Ok((uid, gid));
        }
        self.materialize_stage(stage)?;
        let root = stage.tree.as_ref().expect("materialized").root.clone();
        let passwd = read_image_text(&root, "etc/passwd").unwrap_or_default();
        let mut found: Option<(u64, u64)> = None;
        for line in passwd.lines() {
            let cols: Vec<&str> = line.split(':').collect();
            if cols.len() >= 4 && cols[0] == user {
                let uid: u64 = cols[2]
                    .parse()
                    .map_err(|_| BuildError::new("invalid uid in /etc/passwd"))?;
                let gid: u64 = cols[3]
                    .parse()
                    .map_err(|_| BuildError::new("invalid gid in /etc/passwd"))?;
                found = Some((uid, gid));
                break;
            }
        }
        if found.is_none() && user == "root" {
            found = Some((0, 0));
        }
        let (uid, default_gid) =
            found.ok_or_else(|| BuildError::new(format!("unknown user '{user}' in --chown")))?;
        let gid = match group {
            None => default_gid,
            Some(group) => {
                if let Some(gid) = group_id {
                    gid
                } else if let Some(gid) = lookup_group(&root, group)? {
                    gid
                } else if group == "root" {
                    0
                } else {
                    return Err(BuildError::new(format!(
                        "unknown group '{group}' in --chown"
                    )));
                }
            }
        };
        Ok((uid, gid))
    }

    fn extracted_base(&self, layers: &[Layer], kind: CacheKind) -> Result<ExtractedBase> {
        let key = Store::json_cache_key(&json!([
            "lower-v0",
            self.ids.uids,
            self.ids.gids,
            layers.iter().map(|l| &l.digest).collect::<Vec<_>>(),
        ]));
        let lower = self.store.lower_path(&key);
        let _lock = self.store.lock_entry("lower", &key)?;
        self.store.pin(&lower)?;
        if lower.is_dir() {
            self.store.touch_lower_usage(&key, kind, None);
        } else {
            let started = std::time::Instant::now();
            let temp = tempfile::tempdir_in(&self.workspace_path)?;
            fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755))?;
            for layer in layers {
                unpack::unpack_blob(&self.store, layer, temp.path(), self.ids, false)?;
            }
            trace(format!(
                "extracted base {} in {:?}",
                &key[..12],
                started.elapsed()
            ));
            if !self.store.publish_lower(&key, kind, temp.path())? {
                return Ok(ExtractedBase::Private(temp.keep()));
            }
        }
        Ok(ExtractedBase::Shared(lower))
    }

    fn materialize_stage(&self, stage: &mut StageState) -> Result<()> {
        if stage.tree.is_some() {
            return Ok(());
        }
        let dir = self
            .workspace_path
            .join(format!("stage-{}-plain", stage.index));
        let (tree, applied) = if stage.base_count == 0 {
            fs::create_dir(&dir)?;
            (StageTree::plain(dir), 0)
        } else {
            let base = self.extracted_base(&stage.layers[..stage.base_count], stage.base_kind)?;
            match base {
                ExtractedBase::Private(path) => (StageTree::plain(path), stage.base_count),
                ExtractedBase::Shared(lower) => {
                    let tree = self.writable_base(stage.index, &lower, &dir)?;
                    match tree {
                        Some(tree) => (tree, stage.base_count),
                        None => {
                            // Plain extraction works even on minimal hosts without GNU cp.
                            fs::create_dir(&dir)?;
                            (StageTree::plain(dir), 0)
                        }
                    }
                }
            }
        };
        for layer in &stage.layers[applied..] {
            unpack::unpack_blob(&self.store, layer, &tree.root, self.ids, false)?;
        }
        stage.tree = Some(tree);
        Ok(())
    }

    fn writable_base(&self, index: usize, lower: &Path, dir: &Path) -> Result<Option<StageTree>> {
        #[cfg(target_os = "linux")]
        {
            if self.overlay
                && !self
                    .workspace_path
                    .to_string_lossy()
                    .contains([',', ':', '\\'])
            {
                let base = self.workspace_path.join(format!("stage-{index}-overlay"));
                if let Some(tree) = StageTree::overlay(&base, lower)? {
                    trace("mounted cached base");
                    return Ok(Some(tree));
                }
            }
            // Nested containers often cannot host an overlay upper. Preserve
            // metadata and links *within* the image, never link writable files
            // back to the cache. GNU cp tries CoW first, then a disk copy.
            let started = std::time::Instant::now();
            let result = std::process::Command::new("/bin/cp")
                .args(["--archive", "--preserve=xattr", "--reflink=auto", "--"])
                .arg(lower)
                .arg(dir)
                .stderr(std::process::Stdio::null())
                .status();
            if result.is_ok_and(|s| s.success()) {
                trace(format!("copied cached base in {:?}", started.elapsed()));
                return Ok(Some(StageTree::plain(dir.to_owned())));
            }
            if dir.exists() {
                fs::remove_dir_all(dir)?;
            }
        }
        Ok(None)
    }

    fn append_layer(
        &self,
        stage: &mut StageState,
        layer: Layer,
        tree_reflects: bool,
        raw_apply: Option<&Path>,
    ) -> Result<()> {
        if let Some(tree) = &stage.tree {
            if !tree_reflects {
                if let Some(raw) = raw_apply {
                    unpack::unpack_raw_tar(raw, &tree.root, self.ids)?;
                } else {
                    unpack::unpack_blob(&self.store, &layer, &tree.root, self.ids, false)?;
                }
            }
        }
        stage.layers.push(layer);
        Ok(())
    }

    fn exec_run(
        &self,
        stage: &mut StageState,
        instruction: &Instruction,
        stages: &mut [StageState],
        plan: &Plan,
    ) -> Result<()> {
        let vars = self.vars(stage);
        let parsed = parse_run_prefix(&instruction.args, &vars)?;
        let body = parsed.body.trim();
        if body.is_empty() {
            return Err(BuildError::new("RUN requires a command"));
        }
        let shell = stage
            .config
            .get("Shell")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .filter(|shell| !shell.is_empty())
            .unwrap_or_else(|| vec!["/bin/sh".into(), "-c".into()]);
        let argv = if !instruction.heredocs.is_empty()
            && instruction.heredocs.len() == 1
            && body == instruction.heredocs[0].raw_token
        {
            let script = instruction.heredocs[0].content.clone();
            let shebang = script
                .lines()
                .next()
                .and_then(|line| line.strip_prefix("#!"))
                .map(str::trim)
                .filter(|line| !line.is_empty());
            let mut command = if let Some(shebang) = shebang {
                let mut parts: Vec<String> =
                    shebang.split_whitespace().map(str::to_string).collect();
                parts.push("-c".into());
                parts
            } else {
                shell
            };
            command.push(script);
            command
        } else if !instruction.heredocs.is_empty() {
            let mut script = body.to_string();
            for heredoc in &instruction.heredocs {
                script.push('\n');
                script.push_str(&heredoc.content);
                if !heredoc.content.ends_with('\n') {
                    script.push('\n');
                }
                script.push_str(&heredoc.marker);
                script.push('\n');
            }
            let mut command = shell;
            command.push(script);
            command
        } else if body.starts_with('[') {
            let values = dockerfile::parse_json_strings(body, instruction.line)?;
            if values.is_empty() {
                return Err(BuildError::new("RUN JSON array cannot be empty"));
            }
            values
        } else {
            let mut command = shell;
            command.push(body.to_string());
            command
        };
        let cwd = self.workdir(stage);
        let user_setting = stage
            .config
            .get("User")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let offline = match parsed.network {
            Some(false) if self.opts.network == NetworkMode::Default => false,
            _ => self.opts.network == NetworkMode::None || parsed.network == Some(true),
        };
        let mounts = self.parse_run_mounts(&parsed.mounts, stage, &cwd, plan, stages)?;
        let mut mount_key = Vec::new();
        let mut cacheable = !self.opts.no_cache;
        for mount in &mounts {
            match &mount.kind {
                RunMountKind::Secret { id, required, mode } => {
                    let digest = match self.opts.secrets.get(id) {
                        Some(path) => match fs::read(path) {
                            Ok(bytes) => crate::store::sha256_hex(&bytes),
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                                if *required {
                                    return Err(BuildError::new(format!(
                                        "required build secret '{id}' was not found"
                                    )));
                                }
                                "missing".to_string()
                            }
                            Err(e) => {
                                return Err(BuildError::new(format!(
                                    "read build secret '{id}': {e}"
                                )));
                            }
                        },
                        None => {
                            if *required {
                                return Err(BuildError::new(format!(
                                    "required build secret '{id}' was not provided"
                                )));
                            }
                            "missing".to_string()
                        }
                    };
                    mount_key.push(json!(["secret", mount.target, id, required, digest, mode]));
                }
                _ => {
                    mount_key.push(mount.cache_key(stages)?);
                    if matches!(
                        mount.kind,
                        RunMountKind::BindContext { .. } | RunMountKind::BindNamedContext { .. }
                    ) {
                        cacheable = false;
                    }
                }
            }
        }
        let cache_env = self.env_for_run(stage, None, false);
        let cache_key = cacheable.then(|| {
            let input = json!([
                "run-v0",
                plan.platform.to_string(),
                self.ids.uids,
                self.ids.gids,
                stage.ancestry(),
                argv,
                cache_env,
                cwd,
                offline,
                user_setting,
                mount_key,
            ]);
            Store::json_cache_key(&input)
        });
        let kind = if instruction.dependency_step {
            CacheKind::Dependencies
        } else {
            CacheKind::Application
        };
        // Recheck the receipt after acquiring the lock. A concurrent build
        // may have completed the same step while we waited.
        let _run_lock = cache_key
            .as_deref()
            .map(|key| self.store.lock_entry("run", key))
            .transpose()?;
        if let Some(key) = &cache_key
            && self.reuse_step(stage, key, "run")?
        {
            return Ok(());
        }

        self.materialize_stage(stage)?;
        let run_user = self.resolve_run_user(stage, &user_setting)?;
        let env = self.env_for_run(stage, run_user.as_ref(), true);
        let tree_root = stage.tree.as_ref().expect("materialized").root.clone();
        let (mount_specs, keeps) = self.build_run_mounts(&mounts, stages, &self.workspace_path)?;
        let capture = if self.opts.capture_output {
            Some(tempfile::NamedTempFile::new_in(&self.workspace_path)?)
        } else {
            None
        };
        let snap_started = std::time::Instant::now();
        let before = layer::snapshot(&tree_root)?;
        trace(format!("snapshot before {:?}", snap_started.elapsed()));
        let run_started = std::time::Instant::now();
        let timeout = (self.opts.run_timeout_secs != 0)
            .then(|| std::time::Duration::from_secs(self.opts.run_timeout_secs));
        let result = exec::run_isolated_as(
            &tree_root,
            &cwd,
            &argv,
            &env,
            offline,
            &mount_specs,
            run_user,
            capture.as_ref().map(|file| file.path()),
            timeout,
        );
        trace(format!("run command {:?}", run_started.elapsed()));
        drop(keeps);
        if let Err(error) = result {
            let mut message = error.to_string();
            if let Some(capture) = &capture
                && let Ok(bytes) = fs::read(capture.path())
            {
                let text = String::from_utf8_lossy(&bytes);
                let trimmed = text.trim_end();
                if !trimmed.is_empty() {
                    let chars: Vec<char> = trimmed.chars().collect();
                    let tail: String = if chars.len() > 4000 {
                        chars[chars.len() - 4000..].iter().collect()
                    } else {
                        trimmed.to_string()
                    };
                    message.push_str("\n--- RUN output ---\n");
                    message.push_str(&tail);
                }
            }
            return Err(BuildError::new(format!(
                "{message} (command: {})",
                command_preview(&argv)
            )));
        }
        let snap_started = std::time::Instant::now();
        let after = layer::snapshot(&tree_root)?;
        trace(format!("snapshot after {:?}", snap_started.elapsed()));
        let temp = NamedTempFile::new_in(&self.workspace_path)?;
        let tar_path = temp.path().to_path_buf();
        let delta_started = std::time::Instant::now();
        let delta = layer::write_delta(&tree_root, &before, &after, &tar_path, self.ids)?;
        trace(format!("write delta {:?}", delta_started.elapsed()));
        if let Some(diff_id) = delta {
            let store_started = std::time::Instant::now();
            let layer = self.store.store_layer_from_tar(&tar_path, &diff_id)?;
            trace(format!("store delta layer {:?}", store_started.elapsed()));
            self.append_layer(stage, layer.clone(), true, None)?;
            if let Some(key) = &cache_key {
                self.store.write_step(key, Some(&layer), kind)?;
            }
            self.record_history(stage, "run", true);
        } else {
            if let Some(key) = &cache_key {
                self.store.write_step(key, None, kind)?;
            }
            self.record_history(stage, "run", false);
        }
        drop(temp);
        Ok(())
    }

    fn resolve_run_user(&self, stage: &StageState, raw: &str) -> Result<Option<exec::RunUser>> {
        self.resolve_run_user_inner(stage, raw, true)
    }

    fn resolve_run_user_unmapped(
        &self,
        stage: &StageState,
        raw: &str,
    ) -> Result<Option<exec::RunUser>> {
        self.resolve_run_user_inner(stage, raw, false)
    }

    fn resolve_run_user_inner(
        &self,
        stage: &StageState,
        raw: &str,
        require_mapping: bool,
    ) -> Result<Option<exec::RunUser>> {
        let raw = raw.trim();
        if raw.is_empty()
            || matches!(
                raw,
                "0" | "0:0" | "root" | "root:root" | "0:root" | "root:0"
            )
        {
            return Ok(None);
        }
        let (user, group) = match raw.split_once(':') {
            Some((user, group)) => (user, Some(group)),
            None => (raw, None),
        };
        if user.is_empty() || group == Some("") {
            return Err(BuildError::new(format!("invalid RUN user '{raw}'")));
        }
        let numeric = |value: &str| -> Option<u64> {
            if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
                value.parse::<u64>().ok().filter(|n| *n <= 4_294_967_294)
            } else {
                None
            }
        };
        let root = &stage
            .tree
            .as_ref()
            .expect("materialized before user resolution")
            .root;
        let passwd = read_image_text(root, "etc/passwd").unwrap_or_default();
        let mut passwd_name: Option<String> = None;
        let mut passwd_home: Option<String> = None;
        let (uid, default_gid) = if let Some(uid) = numeric(user) {
            let mut gid = 0u64;
            for line in passwd.lines() {
                let cols: Vec<&str> = line.split(':').collect();
                if cols.len() >= 4 && cols[2].parse::<u64>().ok() == Some(uid) {
                    if let Ok(found) = cols[3].parse::<u64>() {
                        gid = found;
                    }
                    passwd_name = Some(cols[0].to_string());
                    if let Some(home) = cols.get(5).filter(|home| home.starts_with('/')) {
                        passwd_home = Some((*home).to_string());
                    }
                    break;
                }
            }
            (uid, gid)
        } else if user == "root" {
            passwd_name = Some("root".to_string());
            for line in passwd.lines() {
                let cols: Vec<&str> = line.split(':').collect();
                if cols.len() >= 4 && cols[0] == "root" {
                    if let Some(home) = cols.get(5).filter(|home| home.starts_with('/')) {
                        passwd_home = Some((*home).to_string());
                    }
                    break;
                }
            }
            (0, 0)
        } else {
            let mut found = None;
            for line in passwd.lines() {
                let cols: Vec<&str> = line.split(':').collect();
                if cols.len() >= 4 && cols[0] == user {
                    let uid: u64 = cols[2]
                        .parse()
                        .map_err(|_| BuildError::new("invalid uid in /etc/passwd"))?;
                    let gid: u64 = cols[3]
                        .parse()
                        .map_err(|_| BuildError::new("invalid gid in /etc/passwd"))?;
                    passwd_name = Some(user.to_string());
                    if let Some(home) = cols.get(5).filter(|home| home.starts_with('/')) {
                        passwd_home = Some((*home).to_string());
                    }
                    found = Some((uid, gid));
                    break;
                }
            }
            found.ok_or_else(|| {
                BuildError::new(format!("unknown RUN user '{user}' in /etc/passwd"))
            })?
        };
        let gid = match group {
            None => default_gid,
            Some(group) => {
                if let Some(gid) = numeric(group) {
                    gid
                } else if group == "root" {
                    0
                } else {
                    lookup_group(root, group)?.ok_or_else(|| {
                        BuildError::new(format!("unknown RUN group '{group}' in /etc/group"))
                    })?
                }
            }
        };
        if uid > 4_294_967_294 || gid > 4_294_967_294 {
            return Err(BuildError::new(format!("invalid RUN user IDs in '{raw}'")));
        }
        if require_mapping && (uid >= self.ids.uids || gid >= self.ids.gids) {
            return Err(BuildError::new(format!(
                "RUN as '{raw}' needs mapped IDs (uid {uid}, gid {gid}) in the build user namespace; configure subordinate UID/GID ranges"
            )));
        }
        let mut supplementary_gids = Vec::new();
        if group.is_none()
            && let Some(username) = &passwd_name
            && let Some(groups) = read_image_text(root, "etc/group")
        {
            for line in groups.lines() {
                let cols: Vec<&str> = line.split(':').collect();
                if cols.len() >= 4
                    && let Ok(group_id) = cols[2].parse::<u64>()
                    && group_id != gid
                    && cols[3].split(',').any(|member| member == username)
                {
                    if group_id > 4_294_967_294 {
                        continue;
                    }
                    if require_mapping && group_id >= self.ids.gids {
                        return Err(BuildError::new(format!(
                            "RUN as '{raw}' supplementary group {group_id} is outside the mapped GID range; configure subordinate GID ranges"
                        )));
                    }
                    let gid = group_id as u32;
                    if !supplementary_gids.contains(&gid) {
                        supplementary_gids.push(gid);
                    }
                }
            }
        }
        Ok(Some(exec::RunUser {
            uid: uid as u32,
            gid: gid as u32,
            supplementary_gids,
            home: passwd_home,
        }))
    }

    fn parse_run_mounts(
        &self,
        raws: &[String],
        stage: &StageState,
        _cwd: &str,
        plan: &Plan,
        stages: &[StageState],
    ) -> Result<Vec<RunMount>> {
        let mut out: Vec<RunMount> = Vec::new();
        let mut seen_targets: BTreeSet<String> = BTreeSet::new();
        for raw in raws {
            let options = parse_mount_options(raw)?;
            let kind = options.get("type").map(String::as_str).unwrap_or("bind");
            if kind == "ssh" {
                return Err(BuildError::unsupported(
                    "RUN --mount=type=ssh requires BuildKit",
                ));
            }
            let secret_id = if kind == "secret" {
                let id = options
                    .get("id")
                    .cloned()
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| BuildError::new("secret mounts require id"))?;
                if id.contains('/') || id.contains('\0') {
                    return Err(BuildError::new(format!("invalid secret id '{id}'")));
                }
                Some(id)
            } else {
                None
            };
            let target_raw = match options.get("target") {
                Some(target) => target.clone(),
                None => match &secret_id {
                    Some(id) => format!("/run/secrets/{id}"),
                    None => return Err(BuildError::new("RUN --mount requires target")),
                },
            };
            let target_raw = target_raw.as_str();
            if !target_raw.starts_with('/') {
                return Err(BuildError::new(format!(
                    "RUN --mount target must be absolute: '{target_raw}'"
                )));
            }
            let target = exec::normalize_image_path(target_raw)?;
            if target == "/"
                || target == "/proc"
                || target.starts_with("/proc/")
                || target == "/dev"
                || target.starts_with("/dev/")
                || target == "/etc/hosts"
                || target == "/etc/resolv.conf"
            {
                return Err(BuildError::new(format!(
                    "RUN --mount target '{target}' is reserved"
                )));
            }
            if !seen_targets.insert(target.clone()) {
                return Err(BuildError::new(format!(
                    "duplicate RUN --mount target '{target}'"
                )));
            }
            let mount = match kind {
                "cache" => {
                    if options.contains_key("from") || options.contains_key("source") {
                        return Err(BuildError::unsupported(
                            "cache mounts cannot specify from or source",
                        ));
                    }
                    let id = options
                        .get("id")
                        .cloned()
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| format!("target:{target}"));
                    let sharing = match options.get("sharing").map(String::as_str) {
                        None | Some("shared") => Sharing::Shared,
                        Some("locked") => Sharing::Locked,
                        Some("private") => Sharing::Private,
                        Some(other) => {
                            return Err(BuildError::new(format!(
                                "unknown cache sharing mode '{other}'"
                            )));
                        }
                    };
                    let read_only = options
                        .get("readonly")
                        .map_or(Ok(false), |v| parse_bool(v))?;
                    let mode = match options.get("mode") {
                        Some(value) => parse_octal_mode(value)?,
                        None => 0o755,
                    };
                    let parse_id = |key: &str| -> Result<Option<u64>> {
                        let Some(raw) = options.get(key) else {
                            return Ok(None);
                        };
                        let value: u64 = raw.parse().map_err(|_| {
                            BuildError::new(format!("invalid cache mount {key} '{raw}'"))
                        })?;
                        if value > 4_294_967_295 {
                            return Err(BuildError::new(format!("cache mount {key} out of range")));
                        }
                        Ok(Some(value))
                    };
                    let uid = parse_id("uid")?;
                    let gid = parse_id("gid")?;
                    RunMount {
                        target,
                        kind: RunMountKind::Cache {
                            id,
                            sharing,
                            read_only,
                            mode,
                            uid,
                            gid,
                        },
                    }
                }
                "bind" => {
                    let read_only = options
                        .get("readonly")
                        .map_or(Ok(true), |v| parse_bool(v))?;
                    let source = options.get("source").cloned().unwrap_or_default();
                    match options.get("from") {
                        Some(from) if from != "context" => match plan.find_stage(from) {
                            Ok(stage_index) => {
                                if stage_index >= stage.index {
                                    return Err(BuildError::new(format!(
                                        "RUN --mount from={from} must refer to an earlier build stage"
                                    )));
                                }
                                let _ = stages;
                                RunMount {
                                    target,
                                    kind: RunMountKind::BindStage {
                                        stage: stage_index,
                                        source: strip_leading_slash(&source),
                                        read_only,
                                    },
                                }
                            }
                            Err(_) if self.named_contexts.contains_key(from) => RunMount {
                                target,
                                kind: RunMountKind::BindNamedContext {
                                    name: from.clone(),
                                    source: strip_leading_slash(&source),
                                    read_only,
                                },
                            },
                            Err(_) => {
                                return Err(BuildError::new(format!(
                                    "RUN --mount from='{from}' is not an earlier stage or named context"
                                )));
                            }
                        },
                        _ => RunMount {
                            target,
                            kind: RunMountKind::BindContext {
                                source: source.to_string(),
                                read_only,
                            },
                        },
                    }
                }
                "secret" => {
                    if options.contains_key("from")
                        || options.contains_key("source")
                        || options.contains_key("env")
                    {
                        return Err(BuildError::unsupported(
                            "secret mounts support only id, target, required, and mode",
                        ));
                    }
                    let id = secret_id.expect("secret id");
                    let required = options
                        .get("required")
                        .map_or(Ok(false), |v| parse_bool(v))?;
                    let mode = match options.get("mode") {
                        Some(value) => parse_octal_mode(value)?,
                        None => 0o400,
                    };
                    RunMount {
                        target,
                        kind: RunMountKind::Secret { id, required, mode },
                    }
                }
                "tmpfs" => {
                    for key in options.keys() {
                        if !matches!(key.as_str(), "type" | "target") {
                            return Err(BuildError::unsupported(format!(
                                "unsupported tmpfs mount option '{key}'"
                            )));
                        }
                    }
                    RunMount {
                        target,
                        kind: RunMountKind::Tmpfs,
                    }
                }
                other => {
                    return Err(BuildError::new(format!(
                        "unknown RUN --mount type '{other}'"
                    )));
                }
            };
            out.push(mount);
        }
        Ok(out)
    }

    fn prepare_bind_mount(
        &self,
        root: &Path,
        source: &str,
        read_only: bool,
        filter: Option<&IgnoreRules>,
        keeps: &mut RunKeeps,
    ) -> Result<(PathBuf, bool)> {
        let filter_active = filter.is_some_and(|rules| !rules.is_empty());
        if !filter_active && read_only {
            return resolve_bind_source(root, source);
        }
        let temp = tempfile::tempdir_in(&self.workspace_path)?;
        if filter_active {
            let dest = temp.path().join("context");
            copy_filtered_context(root, &dest, filter.expect("active filter"))?;
            let resolved = resolve_bind_source(&dest, source)?;
            keeps.temps.push(temp);
            Ok(resolved)
        } else {
            let (source_path, is_file) = resolve_bind_source(root, source)?;
            let dest = temp.path().join("source");
            copy_mount_entry(&source_path, &dest, 0)?;
            keeps.temps.push(temp);
            Ok((dest, is_file))
        }
    }

    fn build_run_mounts(
        &self,
        mounts: &[RunMount],
        stages: &mut [StageState],
        workspace: &Path,
    ) -> Result<(Vec<MountSpec>, RunKeeps)> {
        let mut specs = Vec::new();
        let mut keeps = RunKeeps::default();
        for mount in mounts {
            match &mount.kind {
                RunMountKind::Cache {
                    id,
                    sharing,
                    read_only,
                    mode,
                    uid,
                    gid,
                } => {
                    let apply_owner = |path: &Path| -> Result<()> {
                        fs::set_permissions(path, fs::Permissions::from_mode(*mode))?;
                        if uid.is_some() || gid.is_some() {
                            std::os::unix::fs::chown(
                                path,
                                uid.map(|v| v as u32),
                                gid.map(|v| v as u32),
                            )
                            .map_err(|e| BuildError::new(format!("chown cache mount: {e}")))?;
                        }
                        Ok(())
                    };
                    let dir = if *sharing == Sharing::Private {
                        let temp = tempfile::tempdir_in(workspace)?;
                        let path = temp.path().to_path_buf();
                        keeps.temps.push(temp);
                        apply_owner(&path)?;
                        path
                    } else {
                        let key = crate::store::sha256_hex(
                            format!(
                                "cache-v0\n{id}\n{mode}\n{}\n{}",
                                uid.map_or_else(|| "default".to_string(), |v| v.to_string()),
                                gid.map_or_else(|| "default".to_string(), |v| v.to_string())
                            )
                            .as_bytes(),
                        );
                        let path = self.store.cache_mount_path(&key);
                        self.store.pin(&path)?;
                        if !path.is_dir() {
                            fs::create_dir_all(&path)?;
                            let _ = apply_owner(&path);
                        }
                        let kind = match mount.target.as_str() {
                            "/tako/cache"
                            | "/usr/local/cargo/registry"
                            | "/usr/local/cargo/git" => CacheKind::Downloads,
                            _ => CacheKind::Compilation,
                        };
                        self.store.touch_cache_usage(&key, kind);
                        let lock_path = self.store.lock_path(&key);
                        if let Some(parent) = lock_path.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        let file = File::options()
                            .read(true)
                            .write(true)
                            .create(true)
                            .truncate(false)
                            .open(&lock_path)?;
                        let op = if *sharing == Sharing::Locked {
                            libc::LOCK_EX
                        } else {
                            libc::LOCK_SH
                        };
                        loop {
                            let result = unsafe { libc::flock(file.as_raw_fd(), op) };
                            if result == 0 {
                                break;
                            }
                            let err = std::io::Error::last_os_error();
                            if err.raw_os_error() != Some(libc::EINTR) {
                                return Err(BuildError::new(format!("lock cache mount: {err}")));
                            }
                        }
                        keeps.locks.push(file);
                        path
                    };
                    specs.push(MountSpec::bind(dir, mount.target.clone(), *read_only));
                }
                RunMountKind::BindStage {
                    stage: source_stage,
                    source,
                    read_only,
                } => {
                    self.materialize_stage(&mut stages[*source_stage])?;
                    let root = stages[*source_stage]
                        .tree
                        .as_ref()
                        .expect("materialized")
                        .root
                        .clone();
                    let (host, is_file) =
                        self.prepare_bind_mount(&root, source, *read_only, None, &mut keeps)?;
                    specs.push(if is_file {
                        MountSpec::bind_file(host, mount.target.clone(), *read_only)
                    } else {
                        MountSpec::bind(host, mount.target.clone(), *read_only)
                    });
                }
                RunMountKind::BindContext { source, read_only } => {
                    let (host, is_file) = self.prepare_bind_mount(
                        &self.context,
                        source,
                        *read_only,
                        Some(&self.ignore),
                        &mut keeps,
                    )?;
                    specs.push(if is_file {
                        MountSpec::bind_file(host, mount.target.clone(), *read_only)
                    } else {
                        MountSpec::bind(host, mount.target.clone(), *read_only)
                    });
                }
                RunMountKind::BindNamedContext {
                    name,
                    source,
                    read_only,
                } => {
                    let root = self.named_contexts.get(name).ok_or_else(|| {
                        BuildError::new(format!("named context '{name}' is not available"))
                    })?;
                    let filter = if self.opts.named_context_bases.contains_key(name) {
                        None
                    } else if root.join(".dockerignore").is_file() {
                        Some(load_context_ignore(root)?)
                    } else {
                        None
                    };
                    let (host, is_file) = self.prepare_bind_mount(
                        root,
                        source,
                        *read_only,
                        filter.as_ref(),
                        &mut keeps,
                    )?;
                    specs.push(if is_file {
                        MountSpec::bind_file(host, mount.target.clone(), *read_only)
                    } else {
                        MountSpec::bind(host, mount.target.clone(), *read_only)
                    });
                }
                RunMountKind::Secret { id, mode, .. } => {
                    let Some(path) = self.opts.secrets.get(id) else {
                        continue;
                    };
                    if !path.is_file() {
                        continue;
                    }
                    let bytes = fs::read(path)
                        .map_err(|e| BuildError::new(format!("read build secret '{id}': {e}")))?;
                    if bytes.len() > 16 * 1024 * 1024 {
                        return Err(BuildError::new(format!(
                            "build secret '{id}' exceeds 16 MiB"
                        )));
                    }
                    let temp = tempfile::tempdir_in(workspace)?;
                    let secret_path = temp.path().join("secret");
                    fs::write(&secret_path, &bytes)?;
                    fs::set_permissions(
                        &secret_path,
                        fs::Permissions::from_mode((*mode & 0o777).max(0o400)),
                    )?;
                    keeps.temps.push(temp);
                    specs.push(MountSpec::bind_file(
                        secret_path,
                        mount.target.clone(),
                        true,
                    ));
                }
                RunMountKind::Tmpfs => {
                    specs.push(MountSpec::tmpfs(mount.target.clone()));
                }
            }
        }
        Ok((specs, keeps))
    }
}

#[derive(Default)]
struct RunKeeps {
    locks: Vec<File>,
    temps: Vec<tempfile::TempDir>,
}

use std::os::fd::AsRawFd;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sharing {
    Shared,
    Locked,
    Private,
}

#[derive(Debug)]
struct RunMount {
    target: String,
    kind: RunMountKind,
}

#[derive(Debug)]
enum RunMountKind {
    Cache {
        id: String,
        sharing: Sharing,
        read_only: bool,
        mode: u32,
        uid: Option<u64>,
        gid: Option<u64>,
    },
    BindStage {
        stage: usize,
        source: String,
        read_only: bool,
    },
    BindContext {
        source: String,
        read_only: bool,
    },
    BindNamedContext {
        name: String,
        source: String,
        read_only: bool,
    },
    Secret {
        id: String,
        required: bool,
        mode: u32,
    },
    Tmpfs,
}

impl RunMount {
    fn cache_key(&self, stages: &[StageState]) -> Result<Value> {
        Ok(match &self.kind {
            RunMountKind::Cache {
                id,
                sharing,
                read_only,
                mode,
                uid,
                gid,
            } => json!([
                "cache",
                self.target,
                read_only,
                id,
                format!("{sharing:?}"),
                mode,
                uid,
                gid
            ]),
            RunMountKind::BindStage {
                stage,
                source,
                read_only,
            } => {
                let ancestry: Vec<String> = stages
                    .get(*stage)
                    .map(|s| s.layers.iter().map(|l| l.diff_id.clone()).collect())
                    .unwrap_or_default();
                json!([
                    "bind-stage",
                    self.target,
                    read_only,
                    source,
                    stage,
                    ancestry
                ])
            }
            RunMountKind::BindContext { source, read_only } => {
                json!(["bind-context", self.target, read_only, source])
            }
            RunMountKind::BindNamedContext {
                name,
                source,
                read_only,
            } => json!(["bind-named-context", self.target, read_only, name, source]),
            RunMountKind::Secret { id, required, mode } => {
                json!(["secret", self.target, id, required, mode])
            }
            RunMountKind::Tmpfs => json!(["tmpfs", self.target]),
        })
    }
}

struct ParsedRun {
    body: String,
    mounts: Vec<String>,
    network: Option<bool>,
}

fn parse_mount_options(raw: &str) -> Result<BTreeMap<String, String>> {
    let mut options = BTreeMap::new();
    for part in raw.split(',') {
        let (key, value) = match part.split_once('=') {
            Some((key, value)) => (key.trim(), value.trim()),
            None => (part.trim(), "true"),
        };
        let (key, value) = match key {
            "" => return Err(BuildError::new("empty RUN --mount option")),
            "target" | "dst" | "destination" => ("target", value),
            "source" | "src" => ("source", value),
            "readonly" | "ro" => ("readonly", if value == "ro" { "true" } else { value }),
            "readwrite" | "rw" => (
                "readonly",
                if parse_bool(value)? { "false" } else { "true" },
            ),
            "type" | "from" | "id" | "sharing" | "mode" | "size" | "uid" | "gid" | "required"
            | "env" => (key, value),
            _ => {
                return Err(BuildError::new(format!(
                    "unknown RUN --mount option '{key}'"
                )));
            }
        };
        options.insert(key.to_string(), value.to_string());
    }
    Ok(options)
}

fn parse_run_prefix(args: &str, vars: &BTreeMap<String, String>) -> Result<ParsedRun> {
    let mut rest = args.trim_start();
    let mut mounts = Vec::new();
    let mut network = None;
    loop {
        if !rest.starts_with("--") {
            break;
        }
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let token = &rest[..end];
        if token == "--" {
            break;
        }
        let (name, inline_value) = match token.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (token, None),
        };
        let next = rest[end..].trim_start();
        let next_end = next.find(char::is_whitespace).unwrap_or(next.len());
        match name {
            "--mount" => {
                let value = match inline_value {
                    Some(value) => {
                        rest = next;
                        value
                    }
                    None => {
                        if next.is_empty() {
                            return Err(BuildError::new("RUN --mount requires a value"));
                        }
                        let value = next[..next_end].to_string();
                        rest = next[next_end..].trim_start();
                        value
                    }
                };
                mounts.push(dockerfile::expand_value(&value, vars)?);
            }
            "--network" => {
                let value = match inline_value {
                    Some(value) => {
                        rest = next;
                        value
                    }
                    None => {
                        if next.is_empty() {
                            return Err(BuildError::new("RUN --network requires a value"));
                        }
                        let value = next[..next_end].to_string();
                        rest = next[next_end..].trim_start();
                        value
                    }
                };
                network = Some(match value.as_str() {
                    "none" => true,
                    "default" | "host" => false,
                    other => {
                        return Err(BuildError::new(format!(
                            "unknown RUN --network value '{other}'"
                        )));
                    }
                });
            }
            "--security" => {
                let value = match inline_value {
                    Some(value) => {
                        rest = next;
                        value
                    }
                    None => {
                        if next.is_empty() {
                            return Err(BuildError::new("RUN --security requires a value"));
                        }
                        let value = next[..next_end].to_string();
                        rest = next[next_end..].trim_start();
                        value
                    }
                };
                if value == "insecure" {
                    return Err(BuildError::unsupported(
                        "unsupported RUN --security mode 'insecure'",
                    ));
                }
                if value != "sandbox" {
                    return Err(BuildError::new(format!(
                        "unknown RUN --security mode '{value}'"
                    )));
                }
            }
            "--device" => {
                return Err(BuildError::unsupported("RUN --device requires BuildKit"));
            }
            other => {
                return Err(BuildError::new(format!("unknown RUN flag '{other}'")));
            }
        }
    }
    Ok(ParsedRun {
        body: rest.to_string(),
        mounts,
        network,
    })
}

struct CopyFlags {
    from: Option<String>,
    chown: Option<String>,
    chmod: Option<u32>,
}

fn parse_copy_flags(
    args: &str,
    vars: &BTreeMap<String, String>,
    allow_from: bool,
) -> Result<(CopyFlags, String)> {
    let mut flags = CopyFlags {
        from: None,
        chown: None,
        chmod: None,
    };
    let mut rest = args.trim_start();
    loop {
        if !rest.starts_with("--") {
            break;
        }
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let token = &rest[..end];
        let body = token
            .strip_prefix("--")
            .ok_or_else(|| BuildError::new("invalid COPY flag"))?;
        if matches!(body, "link" | "parents" | "exclude" | "keep-git-dir") {
            return Err(BuildError::unsupported(format!(
                "COPY flag --{body} is not supported"
            )));
        }
        let (name, value) = body
            .split_once('=')
            .ok_or_else(|| BuildError::new(format!("COPY flag '{token}' requires a value")))?;
        let value = dockerfile::expand_value(value, vars)?;
        match name {
            "from" => {
                if !allow_from {
                    return Err(BuildError::new("ADD does not support --from"));
                }
                if value.is_empty() {
                    return Err(BuildError::new("COPY --from requires a stage"));
                }
                flags.from = Some(value);
            }
            "chown" => {
                if value.is_empty() {
                    return Err(BuildError::new("COPY --chown requires a value"));
                }
                flags.chown = Some(value);
            }
            "chmod" => {
                flags.chmod = Some(parse_octal_mode(&value)?);
            }
            "link" | "parents" | "exclude" | "keep-git-dir" | "checksum" | "unpack" => {
                return Err(BuildError::unsupported(format!(
                    "COPY flag --{name} is not supported"
                )));
            }
            other => {
                return Err(BuildError::new(format!("unknown COPY flag --{other}")));
            }
        }
        rest = rest[end..].trim_start();
    }
    Ok((flags, rest.to_string()))
}

fn parse_key_values(
    args: &str,
    vars: &BTreeMap<String, String>,
    allow_legacy: bool,
) -> Result<Vec<(String, String)>> {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return Err(BuildError::new("missing key/value arguments"));
    }
    // Detect the legacy `KEY value with spaces` form before lexing.
    let first_end = find_unquoted_space(trimmed).unwrap_or(trimmed.len());
    let first_token = &trimmed[..first_end];
    if allow_legacy && !first_token.contains('=') {
        let key = dockerfile::expand_words(first_token, vars)?;
        if key.len() != 1 || key[0].is_empty() {
            return Err(BuildError::new(format!("invalid key '{first_token}'")));
        }
        validate_key(&key[0])?;
        let rest = trimmed[first_end..].trim();
        if rest.is_empty() {
            return Err(BuildError::new(format!("missing value for '{}'", key[0])));
        }
        let value = dockerfile::expand_value(rest, vars)?;
        return Ok(vec![(key[0].clone(), value)]);
    }
    let words = dockerfile::expand_words(trimmed, vars)?;
    if words.is_empty() {
        return Err(BuildError::new("missing key/value arguments"));
    }
    let mut out = Vec::new();
    for word in words {
        let (key, value) = word
            .split_once('=')
            .ok_or_else(|| BuildError::new(format!("expected KEY=VALUE, got '{word}'")))?;
        validate_key(key)?;
        out.push((key.to_string(), value.to_string()));
    }
    Ok(out)
}

fn validate_key(key: &str) -> Result<()> {
    if key.is_empty()
        || key
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b == b'=' || b == 0)
    {
        return Err(BuildError::new(format!("invalid key '{key}'")));
    }
    Ok(())
}

fn find_unquoted_space(input: &str) -> Option<usize> {
    let mut quote: Option<u8> = None;
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\'' | b'"' => {
                if quote == Some(b) {
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(b);
                }
            }
            b'\\' if quote != Some(b'\'') => {
                i += 1;
            }
            b if quote.is_none() && b.is_ascii_whitespace() => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

fn parse_octal_mode(raw: &str) -> Result<u32> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > 4 || !raw.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return Err(BuildError::new(format!(
            "expected an octal file mode, got '{raw}'"
        )));
    }
    let value = u32::from_str_radix(raw, 8)
        .map_err(|_| BuildError::new(format!("invalid octal mode '{raw}'")))?;
    if value > 0o7777 {
        return Err(BuildError::new(format!("file mode out of range: '{raw}'")));
    }
    Ok(value)
}

fn parse_bool(value: &str) -> Result<bool> {
    match value {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        other => Err(BuildError::new(format!("invalid boolean value '{other}'"))),
    }
}

fn strip_leading_slash(value: &str) -> String {
    value.trim_start_matches('/').to_string()
}

fn resolve_bind_source(root: &Path, relative: &str) -> Result<(PathBuf, bool)> {
    let mut parts: Vec<&str> = Vec::new();
    for part in relative.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                return Err(BuildError::new(format!(
                    "mount source '{relative}' escapes its root"
                )));
            }
            other => {
                if other.contains('\0') {
                    return Err(BuildError::new("mount source contains NUL"));
                }
                parts.push(other);
            }
        }
    }
    if parts.is_empty() {
        return Ok((root.to_path_buf(), false));
    }
    let mut current = root.to_path_buf();
    for (index, part) in parts.iter().enumerate() {
        current.push(part);
        let meta = fs::symlink_metadata(&current)
            .map_err(|e| BuildError::new(format!("resolve mount source /{relative}: {e}")))?;
        if meta.file_type().is_symlink() {
            return Err(BuildError::new(format!(
                "mount source '{relative}' traverses a symlink"
            )));
        }
        if index + 1 < parts.len() {
            if !meta.is_dir() {
                return Err(BuildError::new(format!(
                    "mount source '{relative}' traverses a non-directory"
                )));
            }
            continue;
        }
        if meta.is_dir() {
            return Ok((current, false));
        }
        if meta.is_file() {
            return Ok((current, true));
        }
        return Err(BuildError::new(format!(
            "mount source '{relative}' is not a regular file or directory"
        )));
    }
    unreachable!()
}

fn copy_mount_entry(source: &Path, dest: &Path, depth: u32) -> Result<()> {
    if depth > 256 {
        return Err(BuildError::new("bind mount source tree is too deep"));
    }
    let meta = fs::symlink_metadata(source)
        .map_err(|e| BuildError::new(format!("inspect mount source {}: {e}", source.display())))?;
    if meta.file_type().is_symlink() {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let target = fs::read_link(source)?;
        std::os::unix::fs::symlink(target, dest)?;
        return Ok(());
    }
    if meta.is_dir() {
        fs::create_dir_all(dest)?;
        let mut names = Vec::new();
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            if let Some(name) = entry.file_name().to_str().map(str::to_string) {
                names.push(name);
            }
        }
        names.sort();
        for name in names {
            copy_mount_entry(&source.join(&name), &dest.join(&name), depth + 1)?;
        }
        fs::set_permissions(dest, meta.permissions())?;
        return Ok(());
    }
    if meta.is_file() {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(source, dest)?;
        fs::set_permissions(dest, meta.permissions())?;
        return Ok(());
    }
    Err(BuildError::new(format!(
        "bind mount source {} is a special file",
        source.display()
    )))
}

fn copy_filtered_context(root: &Path, dest: &Path, rules: &IgnoreRules) -> Result<()> {
    copy_filtered_context_entry(root, "", dest, rules, 0)?;
    Ok(())
}

fn copy_filtered_context_entry(
    root: &Path,
    relative: &str,
    dest: &Path,
    rules: &IgnoreRules,
    depth: u32,
) -> Result<bool> {
    if depth > 256 {
        return Err(BuildError::new("build context tree is too deep"));
    }
    let source = if relative.is_empty() {
        root.to_path_buf()
    } else {
        root.join(relative)
    };
    let meta = fs::symlink_metadata(&source)
        .map_err(|e| BuildError::new(format!("inspect build context /{relative}: {e}")))?;
    if !relative.is_empty() && rules.excluded(Path::new(relative)) {
        if meta.is_dir() && !meta.file_type().is_symlink() && rules.has_includes() {
            let mut names = Vec::new();
            for entry in fs::read_dir(&source)? {
                let entry = entry?;
                if let Some(name) = entry.file_name().to_str().map(str::to_string) {
                    names.push(name);
                }
            }
            names.sort();
            let mut any = false;
            for name in names {
                let child = format!("{relative}/{name}");
                if copy_filtered_context_entry(root, &child, &dest.join(&name), rules, depth + 1)? {
                    any = true;
                }
            }
            if any {
                fs::create_dir_all(dest)?;
                fs::set_permissions(dest, meta.permissions())?;
            }
            return Ok(any);
        }
        return Ok(false);
    }
    if meta.file_type().is_symlink() {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let target = fs::read_link(&source)?;
        std::os::unix::fs::symlink(target, dest)?;
        return Ok(true);
    }
    if meta.is_dir() {
        fs::create_dir_all(dest)?;
        let mut names = Vec::new();
        for entry in fs::read_dir(&source)? {
            let entry = entry?;
            if let Some(name) = entry.file_name().to_str().map(str::to_string) {
                names.push(name);
            }
        }
        names.sort();
        for name in names {
            let child = if relative.is_empty() {
                name.clone()
            } else {
                format!("{relative}/{name}")
            };
            copy_filtered_context_entry(root, &child, &dest.join(&name), rules, depth + 1)?;
        }
        fs::set_permissions(dest, meta.permissions())?;
        return Ok(true);
    }
    if meta.is_file() {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&source, dest)?;
        fs::set_permissions(dest, meta.permissions())?;
        return Ok(true);
    }
    Ok(false)
}

fn read_image_text(root: &Path, relative: &str) -> Option<String> {
    let mut current = root.to_path_buf();
    for (index, part) in relative.split('/').enumerate() {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        current.push(part);
        let meta = fs::symlink_metadata(&current).ok()?;
        if meta.file_type().is_symlink() {
            return None;
        }
        if index + 1 == relative.split('/').count() {
            if !meta.is_file() {
                return None;
            }
        } else if !meta.is_dir() {
            return None;
        }
    }
    fs::read_to_string(&current).ok()
}

fn lookup_group(root: &Path, group: &str) -> Result<Option<u64>> {
    let Some(text) = read_image_text(root, "etc/group") else {
        return Ok(None);
    };
    for line in text.lines() {
        let cols: Vec<&str> = line.split(':').collect();
        if cols.len() >= 3 && cols[0] == group {
            let gid: u64 = cols[2]
                .parse()
                .map_err(|_| BuildError::new("invalid gid in /etc/group"))?;
            return Ok(Some(gid));
        }
    }
    Ok(None)
}

fn command_preview(argv: &[String]) -> String {
    let joined = argv.join(" ");
    let mut preview: String = joined.chars().take(120).collect();
    if joined.chars().count() > 120 {
        preview.push_str("...");
    }
    preview
}

#[cfg(target_os = "linux")]
fn mount_overlay(lower: &Path, upper: &Path, work: &Path, merged: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let mut base = Vec::new();
    base.extend_from_slice(b"lowerdir=");
    base.extend_from_slice(lower.as_os_str().as_bytes());
    base.extend_from_slice(b",upperdir=");
    base.extend_from_slice(upper.as_os_str().as_bytes());
    base.extend_from_slice(b",workdir=");
    base.extend_from_slice(work.as_os_str().as_bytes());
    let target = CString::new(merged.as_os_str().as_bytes()).ok();
    let Some(target) = target else {
        return false;
    };
    for suffix in [&b",userxattr"[..], &b""[..]] {
        let mut opts = base.clone();
        opts.extend_from_slice(suffix);
        let Ok(opts_c) = CString::new(opts) else {
            continue;
        };
        let result = unsafe {
            libc::mount(
                c"overlay".as_ptr(),
                target.as_ptr(),
                c"overlay".as_ptr(),
                0,
                opts_c.as_ptr().cast(),
            )
        };
        if result == 0 {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_copy_and_run_flags() {
        let vars = BTreeMap::from([
            ("TARGETARCH".to_string(), "arm64".to_string()),
            ("TAKO_PACKAGE_CACHE".to_string(), "default".to_string()),
        ]);
        let (flags, rest) = parse_copy_flags(
            "--from=build --chown=1000:1000 --chmod=0755 /out/ /app/",
            &vars,
            true,
        )
        .unwrap();
        assert_eq!(flags.from.as_deref(), Some("build"));
        assert_eq!(flags.chown.as_deref(), Some("1000:1000"));
        assert_eq!(flags.chmod, Some(0o755));
        assert_eq!(rest, "/out/ /app/");

        let run = parse_run_prefix(
            "--mount=type=cache,target=/tako/cache,id=cache-${TARGETARCH},sharing=locked --network=none echo hi && echo done",
            &vars,
        )
        .unwrap();
        assert_eq!(run.body, "echo hi && echo done");
        assert_eq!(run.network, Some(true));
        assert_eq!(
            run.mounts,
            vec!["type=cache,target=/tako/cache,id=cache-arm64,sharing=locked"]
        );
        assert!(parse_run_prefix("--unknown=1 true", &vars).is_err());
        assert!(parse_copy_flags("--link=true a b", &vars, true).is_err());
    }

    #[test]
    fn run_mount_aliases_match_docker_and_typos_are_terminal() {
        let cache = parse_mount_options("type=cache,target=/cache").unwrap();
        for alias in ["dst", "destination"] {
            assert_eq!(
                parse_mount_options(&format!("type=cache,{alias}=/cache")).unwrap(),
                cache
            );
        }
        let bind = parse_mount_options("type=bind,source=src,target=/work,readonly=false").unwrap();
        for alias in ["rw", "readwrite", "readwrite=true"] {
            assert_eq!(
                parse_mount_options(&format!("type=bind,src=src,dst=/work,{alias}")).unwrap(),
                bind
            );
        }
        assert_eq!(
            parse_mount_options("type=bind,target=/work,readwrite=false").unwrap()["readonly"],
            "true"
        );
        for invalid in [
            "type=cache,destnation=/cache",
            "type=bind,dst=/work,readwrite=maybe",
        ] {
            assert!(!parse_mount_options(invalid).unwrap_err().is_unsupported());
        }
    }

    #[test]
    fn parses_env_legacy_and_modern_forms() {
        let vars = BTreeMap::from([("BASE".into(), "value".into())]);
        let legacy = parse_key_values("MESSAGE hello world", &vars, true).unwrap();
        assert_eq!(legacy, vec![("MESSAGE".into(), "hello world".into())]);
        let modern = parse_key_values("A=1 B=\"two words\" C=$BASE", &vars, true).unwrap();
        assert_eq!(
            modern,
            vec![
                ("A".into(), "1".into()),
                ("B".into(), "two words".into()),
                ("C".into(), "value".into())
            ]
        );
        assert!(parse_key_values("BROKEN", &vars, false).is_err());
    }

    #[test]
    fn octal_mode_and_bool_validation() {
        assert_eq!(parse_octal_mode("0755").unwrap(), 0o755);
        assert_eq!(parse_octal_mode("644").unwrap(), 0o644);
        assert!(parse_octal_mode("0888").is_err());
        assert!(parse_octal_mode("17555").is_err());
        assert!(parse_bool("true").unwrap());
        assert!(parse_bool("maybe").is_err());
    }
}
