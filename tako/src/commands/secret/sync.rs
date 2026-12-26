use std::collections::BTreeMap;

use crate::context::Ui;
use crate::network::secrets::LastChange;
use crate::output;

fn write_secret_table(
    out: &mut tako_ui::Printer<impl std::io::Write>,
    all_envs: &[String],
    all_names: &[String],
    cell: impl Fn(&str, &str) -> String,
) -> std::io::Result<()> {
    let environments = all_envs
        .iter()
        .map(|env| env.to_uppercase())
        .collect::<Vec<_>>();
    let headers = std::iter::once("SECRET")
        .chain(environments.iter().map(String::as_str))
        .collect::<Vec<_>>();
    // CodeQL[rust/cleartext-logging]: list output shows names and who changed them, never values.
    let rows = all_names
        .iter()
        .map(|name| {
            std::iter::once(name.to_owned())
                .chain(all_envs.iter().map(|env| cell(env, name)))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    out.table(&headers, &rows)
}

pub(super) async fn list_secrets(
    ui: Ui,
    context: &crate::commands::project_context::ProjectContext,
) -> Result<(), Box<dyn std::error::Error>> {
    let secrets = context.load_secrets(ui)?;

    if secrets.is_empty() {
        if ui.mode.json {
            return ui.json_result(serde_json::json!({
                "ok": true,
                "command": "secret",
                "secrets": [],
            }));
        }
        output::warning("No secrets configured.");
        output::muted(&format!(
            "Run {} to add a secret.",
            output::strong("tako secret set")
        ));
        return Ok(());
    }

    let all_names = secrets
        .environments
        .values()
        .flat_map(|v| v.names().cloned())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let all_envs = secrets.environment_names();

    let discrepancies = secrets.find_discrepancies();
    let changes = last_changes(ui, context, &all_envs)?;
    let change = |env: &str, name: &str| changes.get(env).and_then(|changes| changes.get(name));

    if ui.mode.json {
        let listed = all_names
            .iter()
            .map(|name| {
                let environments: Vec<&str> = all_envs
                    .iter()
                    .filter(|env| secrets.has_workspace_secret(env, name))
                    .map(|env| env.as_str())
                    .collect();
                let last_changed: serde_json::Map<String, serde_json::Value> = environments
                    .iter()
                    .filter_map(|env| {
                        let value = match change(env, name)? {
                            LastChange::Draft => serde_json::json!({"published": false}),
                            LastChange::Published { device, name } => serde_json::json!({
                                "published": true,
                                "device": name,
                                "device_id": device.to_string(),
                            }),
                        };
                        Some(((*env).to_owned(), value))
                    })
                    .collect();
                serde_json::json!({
                    "name": name,
                    "bindings": environments.iter().map(|e|(*e,secrets.environments[*e].bindings.get(name))).collect::<BTreeMap<_,_>>(),
                    "environments": environments,
                    "last_changed": last_changed,
                })
            })
            .collect::<Vec<_>>();
        return ui.json_result(serde_json::json!({
            "ok": true,
            "command": "secret",
            "secrets": listed,
        }));
    }

    let cell = |env: &str, name: &str| -> String {
        if !secrets.has_workspace_secret(env, name) {
            return "-".into();
        }
        let status = match change(env, name) {
            Some(LastChange::Draft) => "[draft]".into(),
            Some(LastChange::Published { device, name }) => {
                format!("[set] by {}", device_label(device, name.as_deref()))
            }
            None => "[set]".into(),
        };
        format!("{status} → {}", secrets.environments[env].targets(name))
    };

    if ui.mode.is_pretty() {
        write_secret_table(&mut ui.stderr(), &all_envs, &all_names, cell)?;
    } else {
        for name in &all_names {
            let envs_with_secret: Vec<String> = all_envs
                .iter()
                .filter(|env| secrets.has_workspace_secret(env, name))
                .map(|env| {
                    let status = match change(env, name) {
                        Some(LastChange::Draft) => format!("{env} (draft)"),
                        Some(LastChange::Published { device, name }) => {
                            format!("{env} (by {})", device_label(device, name.as_deref()))
                        }
                        None => env.clone(),
                    };
                    format!("{status} → {}", secrets.environments[env].targets(name))
                })
                .collect();
            tracing::info!("{name}: set in {}", envs_with_secret.join(", "));
        }
    }

    // Summary
    if !discrepancies.is_empty() {
        output::warning(&format!(
            "{} secret(s) have discrepancies across environments.",
            output::strong(&discrepancies.len().to_string())
        ));
        output::muted(&format!(
            "Run {} to sync secrets to servers.",
            output::strong("tako secret sync")
        ));
    }

    Ok(())
}

/// Who last changed each secret, by environment and then secret name. Local
/// state only: listing never contacts a server.
fn last_changes(
    ui: Ui,
    context: &crate::commands::project_context::ProjectContext,
    envs: &[String],
) -> Result<BTreeMap<String, BTreeMap<String, LastChange>>, Box<dyn std::error::Error>> {
    let config = crate::config::TakoToml::load_from_file(&context.config_path)?;
    let mut changes = BTreeMap::new();
    for env in envs {
        match crate::network::secrets::last_changes(
            &context.project_dir,
            &config,
            env,
            ui.mode.dry_run,
        ) {
            Ok(env_changes) => {
                changes.insert(env.clone(), env_changes);
            }
            Err(error) => output::warning(&format!(
                "Could not read who last changed the {env} secrets: {error}"
            )),
        }
    }
    Ok(changes)
}

/// A device's name, or the start of its ID once it has left the network.
fn device_label(device: &tako_network::DeviceId, name: Option<&str>) -> String {
    match name {
        Some(name) => name.to_owned(),
        None => device.to_string().chars().take(12).collect(),
    }
}

pub(super) async fn sync_secrets(
    ctx: &crate::context::Ctx,
    context: &crate::commands::project_context::ProjectContext,
    target_env: Option<&str>,
    retry_expired: bool,
    discard_local: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let config = crate::config::TakoToml::load_from_file(&context.config_path)?;
    let app = resolve_app_name(&context.config_path)?;
    let environments = match target_env {
        Some(env) if config.envs.contains_key(env) => vec![env.to_owned()],
        Some(_) => return Err("Environment is not configured in tako.toml".into()),
        // Without --env, sync the environments that have a network.
        None => config
            .envs
            .iter()
            .filter(|(_, spec)| spec.network.is_some())
            .map(|(env, _)| env.clone())
            .collect(),
    };
    if environments.is_empty() {
        return Err(
            "No environment has a network yet. Deploy one, or pass --env to choose its network."
                .into(),
        );
    }
    let ui = ctx.ui;
    let mut actions = Vec::new();
    for env in environments {
        // An environment named here gets a network now if it has none.
        crate::commands::env_network::resolve(
            ui,
            &context.config_path,
            &env,
            crate::commands::env_network::Purpose::Record,
        )?;
        if let Some(name) = discard_local {
            if ui.mode.dry_run {
                return ctx.preview(vec![format!("Discard the local draft of {name} in {env}")]);
            }
            tokio::task::block_in_place(|| {
                crate::network::secrets::restore_draft(&context.project_dir, &app, &env, name)
            })?;
            super::refresh_generated_files_after_secret_change(
                &context.project_dir,
                &context.config_path,
                Some(&env),
            );
            output::success(&format!("Restored {name} from the network in {env}"));
            return Ok(());
        }
        if ui.mode.dry_run {
            actions.push(format!("Publish secret drafts for {env}"));
            continue;
        }
        tokio::task::block_in_place(|| {
            crate::network::secrets::sync_environment(
                &context.project_dir,
                &app,
                &env,
                true,
                retry_expired,
            )
        })?;
        output::success(&format!("Published secret drafts for {env}"));
    }
    if ui.mode.dry_run {
        return ctx.preview(actions);
    }
    super::refresh_generated_files_after_secret_change(
        &context.project_dir,
        &context.config_path,
        target_env,
    );
    output::hint("Values in the network state apply to bound projects on their next deployment.");
    Ok(())
}

pub(super) fn resolve_app_name(
    config_path: &std::path::Path,
) -> Result<String, Box<dyn std::error::Error>> {
    crate::app::require_app_name_from_config_path(config_path)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string()).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_table_keeps_environment_and_status_columns_aligned() {
        let mut bytes = Vec::new();
        write_secret_table(
            &mut tako_ui::Printer::new(&mut bytes),
            &["production".into(), "staging".into()],
            &["TOKEN".into()],
            |env, _| {
                if env == "production" {
                    "[set] by build".to_owned()
                } else {
                    "[draft]".to_owned()
                }
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            "SECRET  PRODUCTION      STAGING\nTOKEN   [set] by build  [draft]\n"
        );
    }
}
