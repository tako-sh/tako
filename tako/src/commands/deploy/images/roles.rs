use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::super::manifest::normalize_main_path;
use crate::build::{BUN_APP, BuildAdapter, ImageRecipe, js};
use crate::config::TakoToml;
use tako_core::container::ContainerWorker;

const DEFAULT_WORKER: &str = "default";

pub(super) struct Roles {
    pub hook: Option<Vec<String>>,
    /// Source path consumed only by the Bun build stage.
    pub bun_hook: Option<String>,
    pub workers: BTreeMap<String, ContainerWorker>,
    pub server_workers: BTreeMap<String, BTreeMap<String, ContainerWorker>>,
}

impl Roles {
    pub(super) fn programs(&self) -> BTreeSet<String> {
        let overrides = self
            .server_workers
            .values()
            .flat_map(|groups| groups.values());
        let commands = self
            .workers
            .values()
            .chain(overrides)
            .map(|worker| &worker.command);
        self.hook
            .iter()
            .chain(commands)
            .filter_map(|argv| argv.first())
            .filter(|program| program.contains('/') && !program.starts_with('/'))
            .cloned()
            .collect()
    }
}

pub(super) fn resolve(
    config: &TakoToml,
    app: &Path,
    env: &str,
    runtime: BuildAdapter,
) -> Result<Roles, String> {
    let mut hook = super::super::resolve_release_command(config, env)
        .map(|command| shlex::split(&command).ok_or("Invalid quoting in release command"))
        .transpose()?;
    let mut bun_hook = None;
    if runtime == BuildAdapter::Bun
        && let Some(program) = hook.as_mut().and_then(|args| args.first_mut())
    {
        if matches!(
            Path::new(program).extension().and_then(|ext| ext.to_str()),
            Some("ts" | "tsx" | "js" | "mjs" | "mts" | "cjs" | "cts" | "jsx")
        ) {
            bun_hook = Some(normalize_main_path(program, "release")?);
            *program = BUN_APP.into();
        } else if ImageRecipe::requires_js_runtime(program) {
            return Err(format!(
                "Generated Bun images do not include `{program}`. Set `release` to the hook file directly (e.g. `migrate.ts`) or use a Dockerfile."
            ));
        }
    }
    let mut groups = BTreeSet::new();
    let workflow_dir = js::js_app_root_dir(app, config.js_app_root()).join("workflows");
    let fallback = if runtime == BuildAdapter::Bun && workflow_dir.is_dir() {
        groups.extend(
            tako_workflows::workflow_lanes_from_dir(&workflow_dir, 0, 10)
                .into_iter()
                .map(|lane| lane.name),
        );
        Some(vec![BUN_APP.into()])
    } else if runtime == BuildAdapter::Go && app.join("cmd/worker/main.go").is_file() {
        groups.insert(DEFAULT_WORKER.to_string());
        Some(vec!["./worker".into()])
    } else {
        None
    };

    let workers_for = |server_name: &str| {
        let server = config
            .servers
            .per_server
            .get(server_name)
            .and_then(|server| server.workflows.as_ref());
        let mut groups = groups.clone();
        if config.workflows.base.run.is_some()
            || server.is_some_and(|server| server.base.run.is_some())
        {
            groups.insert(DEFAULT_WORKER.into());
        }
        groups.extend(config.workflows.groups.keys().cloned());
        if let Some(server) = server {
            groups.extend(server.groups.keys().cloned());
        }
        groups
            .into_iter()
            .map(|group| {
                let effective = config.workflows_for_server_worker(server_name, Some(&group));
                let program = server
                    .and_then(|server| {
                        server
                            .groups
                            .get(&group)
                            .and_then(|group| group.run.as_deref())
                            .or(server.base.run.as_deref())
                    })
                    .or_else(|| {
                        config
                            .workflows
                            .groups
                            .get(&group)
                            .and_then(|config| config.run.as_deref())
                    })
                    .or(config.workflows.base.run.as_deref());

                let command = program
                    .or(fallback.as_deref())
                    .ok_or_else(|| {
                        format!("Configure workflows.{group}.run with an executable in the image")
                    })?
                    .to_vec();
                if runtime == BuildAdapter::Bun
                    && let Some(program) = command.first()
                    && ImageRecipe::requires_js_runtime(program)
                {
                    return Err(format!("Generated Bun images do not include `{program}`. Remove the `run` override for workflow group '{group}' to use the compiled SDK worker or use a Dockerfile."));
                }
                Ok((
                    group,
                    ContainerWorker {
                        command,
                        workers: effective.workers,
                        concurrency: effective.concurrency,
                    },
                ))
            })
            .collect::<Result<BTreeMap<_, _>, String>>()
    };
    let workers = workers_for("")?;
    let server_workers: BTreeMap<_, _> = config
        .servers
        .per_server
        .iter()
        .filter(|(_, server)| server.workflows.is_some())
        .map(|(name, _)| workers_for(name).map(|workers| (name.clone(), workers)))
        .collect::<Result<_, _>>()?;
    if !config.container_options.sdk
        && (!workers.is_empty() || server_workers.values().any(|workers| !workers.is_empty()))
    {
        return Err("Workflow workers require container_options.sdk = true".into());
    }
    Ok(Roles {
        hook,
        bun_hook,
        workers,
        server_workers,
    })
}
