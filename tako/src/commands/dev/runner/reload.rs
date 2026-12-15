use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::{Mutex, mpsc, watch};

use super::super::{
    ScopedLog, compute_dev_env, compute_dev_hosts, inject_dev_allowed_hosts, inject_dev_data_dir,
    inject_dev_secrets, load_dev_tako_toml, watcher,
};

pub(super) struct ConfigReloadLoop {
    pub project_dir: PathBuf,
    pub config_path: PathBuf,
    pub config_key: String,
    pub app_name: String,
    pub variant: Option<String>,
    pub environment: String,
    pub domain: String,
    pub base_domain: Option<String>,
    pub env_state: Arc<Mutex<HashMap<String, String>>>,
    pub hosts_state: Arc<Mutex<Vec<String>>>,
    pub command: Vec<String>,
    pub log_tx: mpsc::Sender<ScopedLog>,
    pub should_exit_tx: watch::Sender<bool>,
    pub readiness_failure_hint: Option<String>,
    pub worker_command: Option<Vec<String>>,
}

pub(super) fn spawn_config_reload_loop(
    ctx: ConfigReloadLoop,
    mut cfg_rx: mpsc::Receiver<watcher::WatchChange>,
) {
    tokio::spawn(async move {
        while let Some(change) = cfg_rx.recv().await {
            if !ctx.config_path.exists() {
                let _ = ctx
                    .log_tx
                    .send(ScopedLog::error(
                        "tako",
                        format!(
                            "{} was removed — stopping dev server",
                            ctx.config_path.display()
                        ),
                    ))
                    .await;
                let _ = ctx.should_exit_tx.send(true);
                return;
            }
            let cfg = match load_dev_tako_toml(&ctx.config_path) {
                Ok(c) => c,
                Err(e) => {
                    let _ = ctx
                        .log_tx
                        .send(ScopedLog::error("tako", format!("tako.toml error: {}", e)))
                        .await;
                    continue;
                }
            };
            if let Err(error) =
                super::super::shared::validate_dev_environment(&cfg, &ctx.environment)
            {
                let _ = ctx.log_tx.send(ScopedLog::error("tako", error)).await;
                continue;
            }
            let adapter =
                match super::super::project::resolve_dev_build_adapter(&ctx.project_dir, &cfg) {
                    Ok(adapter) => adapter,
                    Err(message) => {
                        let _ = ctx
                            .log_tx
                            .send(ScopedLog::error(
                                "tako",
                                format!("Failed to resolve runtime: {message}"),
                            ))
                            .await;
                        continue;
                    }
                };
            // The daemon keeps serving the same database. The app sees the
            // new schema without a restart.
            if change == watcher::WatchChange::Migrations {
                apply_dev_migrations(&ctx, &cfg).await;
                continue;
            }
            if change == watcher::WatchChange::GeneratedDeclarations {
                if cfg.compose.is_none()
                    && adapter.preset_group() == crate::build::PresetGroup::Js
                    && let Err(err) = crate::build::js::write_generated_files_with_schemas(
                        &ctx.project_dir,
                        adapter,
                        &cfg,
                        Some(&ctx.environment),
                        false,
                    )
                {
                    let _ = ctx
                        .log_tx
                        .send(ScopedLog::warn(
                            "tako",
                            format!("Failed to regenerate types: {err}"),
                        ))
                        .await;
                }
                continue;
            }

            for warning in cfg.ignored_reserved_var_warnings() {
                let _ = ctx
                    .log_tx
                    .send(ScopedLog::warn("tako", format!("Validation: {}", warning)))
                    .await;
            }

            let new_hosts = match compute_dev_hosts(
                &ctx.app_name,
                &cfg,
                &ctx.domain,
                ctx.base_domain.as_deref(),
                &ctx.environment,
            ) {
                Ok(hosts) => hosts,
                Err(msg) => {
                    let _ = ctx
                        .log_tx
                        .send(ScopedLog::error(
                            "tako",
                            format!("tako.toml invalid routes: {}", msg),
                        ))
                        .await;
                    continue;
                }
            };

            let mut new_env = compute_dev_env(&cfg, &ctx.environment);
            if cfg.compose.is_none() && adapter.preset_group() == crate::build::PresetGroup::Js {
                new_env.insert("TAKO_APP_ROOT".to_string(), cfg.js_app_root().to_string());
            }
            inject_dev_allowed_hosts(&new_hosts, &mut new_env);
            if let Err(msg) = inject_dev_data_dir(&ctx.project_dir, &mut new_env, &ctx.environment)
            {
                let _ = ctx
                    .log_tx
                    .send(ScopedLog::error(
                        "tako",
                        format!("Failed to prepare TAKO_DATA_DIR: {msg}"),
                    ))
                    .await;
                continue;
            }

            let new_secrets =
                match inject_dev_secrets(&ctx.project_dir, &cfg, &mut new_env, &ctx.environment)
                    .map_err(|e| e.to_string())
                {
                    Ok(secrets) => secrets,
                    Err(msg) => {
                        let _ = ctx
                            .log_tx
                            .send(ScopedLog::warn(
                                "tako",
                                format!("Failed to reload secrets: {}", msg),
                            ))
                            .await;
                        continue;
                    }
                };

            if cfg.compose.is_none()
                && adapter.preset_group() == crate::build::PresetGroup::Js
                && let Err(err) = crate::build::js::write_generated_files_with_schemas(
                    &ctx.project_dir,
                    adapter,
                    &cfg,
                    Some(&ctx.environment),
                    false,
                )
            {
                let _ = ctx
                    .log_tx
                    .send(ScopedLog::warn(
                        "tako",
                        format!("Failed to regenerate types: {err}"),
                    ))
                    .await;
                continue;
            }

            *ctx.env_state.lock().await = new_env.clone();
            let hosts_changed = {
                let mut cur = ctx.hosts_state.lock().await;
                let changed = *cur != new_hosts;
                *cur = new_hosts.clone();
                changed
            };

            let should_register = should_register_for_change(change, hosts_changed);
            if should_register {
                if change == watcher::WatchChange::Secrets {
                    log_restart_reason(&ctx, change).await;
                }
                register_updated_app(&ctx, &cfg, &new_hosts, &new_env, &new_secrets).await;
            } else {
                restart_app_for_change(&ctx, change).await;
            }
        }
    });
}

async fn register_updated_app(
    ctx: &ConfigReloadLoop,
    cfg: &crate::config::TakoToml,
    new_hosts: &[String],
    new_env: &HashMap<String, String>,
    new_secrets: &HashMap<String, String>,
) {
    let storages = match super::load_dev_storages(&ctx.project_dir, cfg, &ctx.environment)
        .map_err(|e| e.to_string())
    {
        Ok(storages) => storages,
        Err(msg) => {
            let _ = ctx
                .log_tx
                .send(ScopedLog::warn(
                    "tako",
                    format!("Failed to reload storages: {msg}"),
                ))
                .await;
            return;
        }
    };
    let databases =
        crate::local_databases::dev_database_paths(&ctx.project_dir, cfg, &ctx.environment);
    let kv = crate::local_databases::dev_kv_files(&ctx.project_dir, cfg, &ctx.environment);
    if !apply_dev_migrations(ctx, cfg).await {
        return;
    }
    let project_dir_display = ctx.project_dir.to_string_lossy();
    let namespace = match crate::commands::dev::resolve_app_name_from_config_path(&ctx.config_path)
    {
        Ok(name) => name,
        Err(error) => {
            let _ = ctx
                .log_tx
                .send(ScopedLog::error("tako", error.to_string()))
                .await;
            return;
        }
    };
    let reg_result =
        crate::dev_server_client::register_app(crate::dev_server_client::RegisterAppRequest {
            app_namespace: &namespace,
            compose: cfg.compose.as_ref(),
            compose_default_host: Some(&ctx.domain),
            compose_base_host: ctx.base_domain.as_deref(),
            config_path: &ctx.config_key,
            config_file: &ctx.config_path.to_string_lossy(),
            environment: &ctx.environment,
            project_dir: &project_dir_display,
            app_name: &ctx.app_name,
            variant: ctx.variant.as_deref(),
            hosts: new_hosts,
            command: &ctx.command,
            env: new_env,
            secrets: new_secrets,
            images: &cfg.images,
            storages: &storages,
            databases: &databases,
            kv: &kv,
            readiness_failure_hint: ctx.readiness_failure_hint.as_deref(),
            worker_command: ctx.worker_command.as_deref(),
            workflow_retention_ms: cfg.workflows.retention_ms,
        })
        .await
        .map_err(|e| e.to_string());
    if let Err(msg) = reg_result {
        let _ = ctx
            .log_tx
            .send(ScopedLog::warn(
                "tako",
                format!("failed to update routing: {}", msg),
            ))
            .await;
    }
}

/// Applies pending development migrations and logs what happened.
async fn apply_dev_migrations(ctx: &ConfigReloadLoop, cfg: &crate::config::TakoToml) -> bool {
    match crate::local_databases::migrate_environment(&ctx.project_dir, cfg, &ctx.environment) {
        Ok(migrated) => {
            for warning in migrated.warnings {
                let _ = ctx.log_tx.send(ScopedLog::warn("tako", warning)).await;
            }
            for line in migrated.applied {
                let _ = ctx.log_tx.send(ScopedLog::info("tako", line)).await;
            }
            true
        }
        Err(error) => {
            let _ = ctx
                .log_tx
                .send(ScopedLog::error(
                    "tako",
                    format!("Migrations failed: {error}"),
                ))
                .await;
            false
        }
    }
}

async fn restart_app_for_change(ctx: &ConfigReloadLoop, change: watcher::WatchChange) {
    log_restart_reason(ctx, change).await;
    let _ = crate::dev_server_client::restart_app(&ctx.config_key).await;
}

async fn log_restart_reason(ctx: &ConfigReloadLoop, change: watcher::WatchChange) {
    let restart_reason = match change {
        watcher::WatchChange::Config => "tako.toml changed, restarting…",
        watcher::WatchChange::Secrets => "Secrets changed, restarting…",
        watcher::WatchChange::Channels => "Channels, presence, or stores changed, restarting…",
        watcher::WatchChange::Workflows => "workflows/ changed, restarting…",
        watcher::WatchChange::GeneratedDeclarations | watcher::WatchChange::Migrations => {
            unreachable!()
        }
    };
    let _ = ctx
        .log_tx
        .send(ScopedLog::info("tako", restart_reason))
        .await;
}

fn should_register_for_change(change: watcher::WatchChange, hosts_changed: bool) -> bool {
    hosts_changed
        || matches!(
            change,
            watcher::WatchChange::Config | watcher::WatchChange::Secrets
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_changes_update_registered_app_before_respawn() {
        assert!(should_register_for_change(
            watcher::WatchChange::Secrets,
            false
        ));
    }

    #[test]
    fn definition_changes_only_restart_current_registration() {
        assert!(!should_register_for_change(
            watcher::WatchChange::Channels,
            false
        ));
        assert!(!should_register_for_change(
            watcher::WatchChange::Workflows,
            false
        ));
    }
}
