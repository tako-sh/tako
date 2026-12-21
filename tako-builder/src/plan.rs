use std::collections::{BTreeMap, HashSet};

use crate::builder::{BuildOptions, NamedBaseImage};
use crate::dockerfile::{self, Instruction};
use crate::platform::Platform;
use crate::reference::ImageRef;
use crate::store::CacheKind;
use crate::{BuildError, Result};

#[derive(Clone, Debug)]
pub enum BaseSpec {
    Scratch,
    Stage(usize),
    Registry(ImageRef),
    NamedContext(String),
}

#[derive(Clone, Debug)]
pub struct StagePlan {
    pub index: usize,
    pub name: Option<String>,
    pub base: BaseSpec,
    pub instructions: Vec<Instruction>,
}

#[derive(Clone, Debug)]
pub struct Plan {
    pub global_args: BTreeMap<String, String>,
    pub stages: Vec<StagePlan>,
    pub target: usize,
    pub platform: Platform,
}

impl Plan {
    pub fn parse(instructions: Vec<Instruction>, opts: &BuildOptions) -> Result<Self> {
        let mut global = builtin_args(opts.platform.clone());
        let mut stages: Vec<StagePlan> = Vec::new();
        let mut current: Option<(Option<String>, BaseSpec, Vec<Instruction>)> = None;
        let mut saw_from = false;

        for instruction in instructions {
            match instruction.keyword.as_str() {
                "from" => {
                    saw_from = true;
                    if let Some((name, base, body)) = current.take() {
                        let index = stages.len();
                        stages.push(StagePlan {
                            index,
                            name,
                            base,
                            instructions: body,
                        });
                    }
                    let (base, name) = parse_from(
                        &instruction.args,
                        &global,
                        opts.platform.clone(),
                        &stages,
                        &opts.named_contexts,
                        &opts.named_context_bases,
                    )?;
                    if let Some(name) = &name {
                        if stages.iter().any(|s| {
                            s.name
                                .as_deref()
                                .is_some_and(|n| n.eq_ignore_ascii_case(name))
                        }) {
                            return Err(BuildError::new(format!(
                                "Dockerfile line {}: duplicate stage name '{}'",
                                instruction.line, name
                            )));
                        }
                    }
                    current = Some((name, base, Vec::new()));
                }
                "arg" if !saw_from => {
                    if let Some((name, value)) =
                        parse_arg(&instruction.args, &global, opts, Some(&global))?
                    {
                        if let Some(value) = value {
                            global.insert(name, value);
                        }
                    }
                }
                "arg" => {
                    let (_, _, body) = current.as_mut().ok_or_else(|| {
                        BuildError::new(format!(
                            "Dockerfile line {}: ARG outside a build stage",
                            instruction.line
                        ))
                    })?;
                    body.push(instruction);
                }
                _ if !saw_from => {
                    return Err(BuildError::new(format!(
                        "Dockerfile line {}: {} is not allowed before the first FROM",
                        instruction.line,
                        instruction.keyword.to_ascii_uppercase()
                    )));
                }
                _ => {
                    let (_, _, body) = current.as_mut().expect("stage exists after FROM");
                    body.push(instruction);
                }
            }
        }
        if let Some((name, base, body)) = current {
            let index = stages.len();
            stages.push(StagePlan {
                index,
                name,
                base,
                instructions: body,
            });
        }
        if stages.is_empty() {
            return Err(BuildError::new("Dockerfile has no FROM instruction"));
        }
        let target = match &opts.target {
            None => stages.len() - 1,
            Some(raw) => {
                if let Ok(index) = raw.parse::<usize>() {
                    if index < stages.len() {
                        index
                    } else {
                        return Err(BuildError::new(format!("unknown build target '{raw}'")));
                    }
                } else if let Some(stage) = stages.iter().find(|s| {
                    s.name
                        .as_deref()
                        .is_some_and(|name| name.eq_ignore_ascii_case(raw))
                }) {
                    stage.index
                } else {
                    return Err(BuildError::new(format!("unknown build target '{raw}'")));
                }
            }
        };
        Ok(Self {
            global_args: global,
            stages,
            target,
            platform: opts.platform.clone(),
        })
    }

    pub fn required_stages(&self) -> Result<HashSet<usize>> {
        fn visit(plan: &Plan, index: usize, required: &mut HashSet<usize>) -> Result<()> {
            let Some(stage) = plan.stages.get(index) else {
                return Err(BuildError::new(format!("unknown stage '{index}'")));
            };
            if !required.insert(index) {
                return Ok(());
            }
            if let BaseSpec::Stage(dependency) = &stage.base {
                visit(plan, *dependency, required)?;
            }
            let mut visit_ref = |raw: &str| -> Result<()> {
                if let Ok(stage_index) = plan.find_stage(raw) {
                    visit(plan, stage_index, required)?;
                }
                Ok(())
            };
            for instruction in &stage.instructions {
                if matches!(instruction.keyword.as_str(), "copy" | "add")
                    && let Some(from) = copy_from_flag(&instruction.args)
                {
                    visit_ref(&from)?;
                }
                if instruction.keyword == "run" {
                    for from in run_mount_froms(&instruction.args) {
                        visit_ref(&from)?;
                    }
                }
            }
            Ok(())
        }
        let mut required = HashSet::new();
        visit(self, self.target, &mut required)?;
        Ok(required)
    }

    pub fn base_kind(&self, reference: &ImageRef) -> CacheKind {
        // A single reference can supply both stages. Keep the higher priority.
        let mut kind = CacheKind::Builder;
        for stage in self.stages.iter().take(self.target + 1) {
            if let BaseSpec::Registry(base) = &stage.base
                && base.canonical_name() == reference.canonical_name()
            {
                if stage.index != self.target {
                    return CacheKind::Builder;
                }
                kind = CacheKind::Runtime;
            }
        }
        kind
    }

    pub fn registry_bases(&self) -> Vec<ImageRef> {
        let Ok(required) = self.required_stages() else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for stage in &self.stages {
            if !required.contains(&stage.index) {
                continue;
            }
            if let BaseSpec::Registry(reference) = &stage.base {
                let key = reference.canonical_name();
                if seen.insert(key) {
                    out.push(reference.clone());
                }
            }
        }
        out
    }

    /// Registry bases needed by FROM plus external COPY/ADD --from=<image>.
    pub fn all_registry_bases(
        &self,
        named_contexts: &BTreeMap<String, std::path::PathBuf>,
    ) -> Vec<ImageRef> {
        let mut out = self.registry_bases();
        let mut seen: HashSet<String> = out.iter().map(|r| r.canonical_name()).collect();
        let Ok(required) = self.required_stages() else {
            return out;
        };
        for stage in &self.stages {
            if !required.contains(&stage.index) {
                continue;
            }
            for instruction in &stage.instructions {
                if !matches!(instruction.keyword.as_str(), "copy" | "add") {
                    continue;
                }
                let Some(from) = copy_from_flag(&instruction.args) else {
                    continue;
                };
                if named_contexts.contains_key(&from)
                    || from.parse::<usize>().is_ok()
                    || self.find_stage(&from).is_ok()
                {
                    continue;
                }
                if let Ok(reference) = ImageRef::parse(&from) {
                    let key = reference.canonical_name();
                    if seen.insert(key) {
                        out.push(reference);
                    }
                }
            }
        }
        out
    }

    pub fn find_stage(&self, raw: &str) -> Result<usize> {
        if let Ok(index) = raw.parse::<usize>() {
            if index < self.stages.len() {
                return Ok(index);
            }
            return Err(BuildError::new(format!("unknown stage '{raw}'")));
        }
        self.stages
            .iter()
            .find(|s| {
                s.name
                    .as_deref()
                    .is_some_and(|name| name.eq_ignore_ascii_case(raw))
            })
            .map(|s| s.index)
            .ok_or_else(|| BuildError::new(format!("unknown stage '{raw}'")))
    }
}

fn builtin_args(platform: Platform) -> BTreeMap<String, String> {
    let host = Platform::host();
    BTreeMap::from([
        ("TARGETPLATFORM".into(), platform.to_string()),
        ("TARGETOS".into(), platform.os.clone()),
        ("TARGETARCH".into(), platform.arch.clone()),
        (
            "TARGETVARIANT".into(),
            platform.variant.clone().unwrap_or_else(|| {
                if platform.arch == "arm64" {
                    "v8".into()
                } else {
                    String::new()
                }
            }),
        ),
        ("BUILDPLATFORM".into(), host.to_string()),
        ("BUILDOS".into(), host.os.clone()),
        ("BUILDARCH".into(), host.arch.clone()),
        (
            "BUILDVARIANT".into(),
            if host.arch == "arm64" {
                "v8".into()
            } else {
                String::new()
            },
        ),
    ])
}

fn parse_from(
    args: &str,
    global: &BTreeMap<String, String>,
    platform: Platform,
    stages: &[StagePlan],
    named_contexts: &BTreeMap<String, std::path::PathBuf>,
    named_bases: &BTreeMap<String, NamedBaseImage>,
) -> Result<(BaseSpec, Option<String>)> {
    let words = dockerfile::expand_words(args, global)?;
    if words.is_empty() {
        return Err(BuildError::new("FROM requires an image reference"));
    }
    let mut index = 0usize;
    if words[index].starts_with("--") {
        let flag = &words[index];
        if let Some(value) = flag.strip_prefix("--platform=") {
            let requested = Platform::parse(value).map_err(|e| {
                BuildError::unsupported(format!("unsupported FROM platform '{value}': {e}"))
            })?;
            if requested.os != platform.os || requested.arch != platform.arch {
                return Err(BuildError::unsupported(format!(
                    "unsupported FROM --platform={value}: does not match the requested target platform {platform}"
                )));
            }
        } else {
            return Err(BuildError::new(format!("unknown FROM flag '{flag}'")));
        }
        index += 1;
    }
    if index >= words.len() {
        return Err(BuildError::new("FROM requires an image reference"));
    }
    let source = words[index].clone();
    index += 1;
    let name = if index == words.len() {
        None
    } else if index + 2 == words.len() && words[index].eq_ignore_ascii_case("as") {
        let name = words[index + 1].clone();
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        {
            return Err(BuildError::new(format!("invalid stage name '{name}'")));
        }
        Some(name)
    } else {
        return Err(BuildError::new("invalid FROM syntax"));
    };
    let base = if source.eq_ignore_ascii_case("scratch") {
        BaseSpec::Scratch
    } else if let Ok(stage_index) = source.parse::<usize>() {
        if stage_index < stages.len() {
            BaseSpec::Stage(stage_index)
        } else {
            BaseSpec::Registry(ImageRef::parse(&source)?)
        }
    } else if let Some(stage) = stages.iter().find(|stage| {
        stage
            .name
            .as_deref()
            .is_some_and(|stage_name| stage_name.eq_ignore_ascii_case(&source))
    }) {
        BaseSpec::Stage(stage.index)
    } else if named_contexts.contains_key(&source) {
        if named_bases.contains_key(&source) {
            BaseSpec::NamedContext(source.clone())
        } else {
            return Err(BuildError::unsupported(format!(
                "unsupported FROM named build context '{source}': image configuration is unavailable"
            )));
        }
    } else {
        BaseSpec::Registry(ImageRef::parse(&source)?)
    };
    Ok((base, name))
}

pub fn parse_arg(
    args: &str,
    vars: &BTreeMap<String, String>,
    opts: &BuildOptions,
    fallback: Option<&BTreeMap<String, String>>,
) -> Result<Option<(String, Option<String>)>> {
    let args = args.trim();
    if args.is_empty() {
        return Err(BuildError::new("ARG requires a name"));
    }
    let (name, default) = match args.split_once('=') {
        Some((name, value)) => (name.trim().to_string(), Some(value.trim())),
        None => (args.to_string(), None),
    };
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-')
    {
        return Err(BuildError::new(format!("invalid ARG name '{name}'")));
    }
    if let Some(value) = opts.build_args.get(&name) {
        return Ok(Some((name, Some(value.clone()))));
    }
    if let Some(default) = default {
        let value = dockerfile::expand_value(default, vars)?;
        return Ok(Some((name, Some(value))));
    }
    if let Some(fallback) = fallback
        && let Some(value) = fallback.get(&name)
    {
        return Ok(Some((name, Some(value.clone()))));
    }
    Ok(Some((name, None)))
}

fn run_mount_froms(args: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = args.trim_start();
    while rest.starts_with("--") {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let token = &rest[..end];
        if token == "--" {
            break;
        }
        let (name, inline) = match token.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (token, None),
        };
        let next = rest[end..].trim_start();
        if name == "--mount" {
            let (value, consumed) = match inline {
                Some(value) => (value.to_string(), 0),
                None => {
                    let next_end = next.find(char::is_whitespace).unwrap_or(next.len());
                    (next[..next_end].to_string(), next_end)
                }
            };
            for part in value.split(',') {
                if let Some(from) = part.trim().strip_prefix("from=") {
                    let from = from.trim_matches(['"', '\\']).to_string();
                    if !from.is_empty() && !from.contains('$') && !out.contains(&from) {
                        out.push(from);
                    }
                }
            }
            rest = if consumed == 0 {
                next
            } else {
                next[consumed..].trim_start()
            };
            continue;
        }
        if matches!(name, "--network" | "--security") && inline.is_none() {
            let next_end = next.find(char::is_whitespace).unwrap_or(next.len());
            rest = next[next_end..].trim_start();
        } else {
            rest = next;
        }
    }
    out
}

/// Read a literal --from flag from raw COPY/ADD arguments, before expansion.
fn copy_from_flag(args: &str) -> Option<String> {
    let mut rest = args.trim_start();
    while rest.starts_with("--") {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let token = &rest[..end];
        if let Some(value) = token.strip_prefix("--from=") {
            let value = value.trim_matches(['"', '\'']);
            if !value.is_empty() && !value.contains('$') {
                return Some(value.to_string());
            }
        }
        rest = rest[end..].trim_start();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(dockerfile: &str) -> BuildOptions {
        let mut opts = BuildOptions::new(std::env::temp_dir());
        opts.platform = Platform::parse("linux/arm64").unwrap();
        opts.dockerfile = None;
        let _ = dockerfile;
        opts
    }

    #[test]
    fn resolves_global_args_stage_names_and_targets() {
        let text = r#"
ARG BASE=alpine:3.22
FROM $BASE AS build
ARG VERSION=1.0
FROM build AS second
FROM debian:bookworm AS runtime
COPY --from=build /out /out
"#;
        let mut opts = options(text);
        opts.build_args.insert("BASE".into(), "busybox:1.37".into());
        let plan = Plan::parse(dockerfile::parse(text).unwrap(), &opts).unwrap();
        assert_eq!(plan.stages.len(), 3);
        assert_eq!(plan.target, 2);
        let bases = plan.registry_bases();
        assert_eq!(bases.len(), 2);
        assert_eq!(bases[0].canonical_name(), "docker.io/library/busybox:1.37");
        assert_eq!(plan.find_stage("BUILD").unwrap(), 0);
        assert_eq!(plan.find_stage("2").unwrap(), 2);
        assert!(matches!(plan.stages[1].base, BaseSpec::Stage(0)));
        assert!(matches!(plan.stages[2].base, BaseSpec::Registry(_)));
    }

    #[test]
    fn resolves_named_image_contexts_and_classifies_stage_platform_limits() {
        let mut opts = options("");
        opts.named_contexts
            .insert("base".into(), std::env::temp_dir());
        opts.named_context_bases.insert(
            "base".into(),
            NamedBaseImage {
                config: serde_json::json!({
                    "config": {"Env": ["APP=base"]},
                    "history": [],
                }),
                layers: Vec::new(),
            },
        );
        let plan = Plan::parse(
            dockerfile::parse("FROM base AS runtime\nCOPY --from=base /a /b\n").unwrap(),
            &opts,
        )
        .unwrap();
        assert!(matches!(plan.stages[0].base, BaseSpec::NamedContext(ref name) if name == "base"));
        assert!(plan.registry_bases().is_empty());
        assert!(plan.all_registry_bases(&opts.named_contexts).is_empty());

        let err = Plan::parse(
            dockerfile::parse("FROM --platform=linux/amd64 alpine AS build\n").unwrap(),
            &options(""),
        )
        .unwrap_err();
        assert!(err.is_unsupported(), "{err}");
    }

    #[test]
    fn rejects_unknown_targets_and_pre_from_instructions() {
        let opts = options("");
        let err = Plan::parse(
            dockerfile::parse("RUN echo hi\nFROM alpine\n").unwrap(),
            &opts,
        )
        .unwrap_err();
        assert!(!err.is_unsupported(), "{err}");
        let mut opts = options("");
        opts.target = Some("missing".into());
        assert!(Plan::parse(dockerfile::parse("FROM alpine\n").unwrap(), &opts).is_err());
    }
}
