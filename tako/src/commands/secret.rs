use crate::build::{self, BuildAdapter, resolve_local_build_adapter};
use crate::config::{SecretsStore, TakoToml};
use crate::context::{Ctx, Ui};
use crate::output;
use clap::Subcommand;
use std::collections::BTreeSet;
use std::path::Path;

mod clear;
mod import;
mod key;
mod sync;
#[cfg(test)]
mod tests;

pub(crate) use key::load_or_create_key_for_set;
pub use key::{ensure_secret_key_available, load_secret_key};
use key::{export_key, import_key};
use sync::{list_secrets, sync_secrets};

/// Refresh generated files (`tako.d.ts` for JS/TS, `tako_secrets.go` for Go)
/// after a secret change. Best-effort — a generation failure doesn't block
/// the secret write itself.
fn refresh_generated_files_after_secret_change(
    project_dir: &Path,
    config_path: &Path,
    environment: Option<&str>,
) {
    let tako_config = match TakoToml::load_from_file(config_path) {
        Ok(cfg) => cfg,
        Err(_) => return,
    };
    let Ok(adapter) = resolve_local_build_adapter(project_dir, &tako_config) else {
        return;
    };
    match adapter {
        BuildAdapter::Bun | BuildAdapter::Node => {
            let _ = build::js::write_tako_declarations_with_config(
                project_dir,
                adapter,
                &tako_config,
                environment,
            );
        }
        BuildAdapter::Go => {
            let _ = build::go::write_secret_accessors_with_config(
                project_dir,
                &tako_config,
                environment,
            );
        }
        BuildAdapter::Rust | BuildAdapter::Unknown => {}
    }
}

#[derive(clap::Args)]
pub struct BindingArgs {
    #[arg(value_parser=tako_network::shared::secret_name)]
    name: String,
    #[arg(long)]
    env: Option<String>,
    /// Target project (defaults to the current project)
    #[arg(long)]
    project: Option<String>,
    /// Target just this service
    #[arg(long)]
    service: Option<String>,
}

#[derive(Subcommand)]
pub enum SecretCommands {
    /// Set a workspace secret. New secrets bind to the current project by default.
    #[command(visible_alias = "add")]
    Set {
        /// Secret name. Lowercase letters are converted to uppercase.
        #[arg(value_parser=tako_network::shared::secret_name)]
        name: String,
        /// Create without granting access to any project
        #[arg(long, conflicts_with = "service")]
        no_bind: bool,
        /// Limit the initial binding to one service
        #[arg(long)]
        service: Option<String>,

        /// Environment to set the secret for
        #[arg(long)]
        env: Option<String>,

        /// Optional expiry date. Use YYYY-MM-DD or "in 30 days".
        #[arg(long)]
        expires_on: Option<String>,
    },

    /// Grant the current project or one service access to a workspace secret
    Bind(BindingArgs),
    /// Stage an encrypted Console export, including all reviewed bindings
    Import {
        file: std::path::PathBuf,
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Revoke the current project's access or remove one service binding
    Unbind(BindingArgs),
    /// Delete a workspace secret and every binding
    #[command(visible_aliases = ["remove", "delete", "del"])]
    Rm {
        /// Secret name
        #[arg(value_parser=tako_network::shared::secret_name)]
        name: String,

        /// Environment to remove from (or all if not specified)
        #[arg(long)]
        env: Option<String>,

        /// Confirm removal of the local draft without prompting
        #[arg(short = 'y', long)]
        yes: bool,
    },

    /// List all secrets
    #[command(visible_aliases = ["ls", "show"])]
    List,

    /// Publish this worktree's secret drafts to the network
    Sync {
        /// Only sync to specific environment
        #[arg(long)]
        env: Option<String>,
        /// Publish current drafts as new operations when a previous retry expired
        #[arg(long)]
        retry_expired: bool,
        /// Restore one draft from the network without publishing any local edits
        #[arg(long,value_parser=tako_network::shared::secret_name,requires="env",conflicts_with="retry_expired",value_name="NAME")]
        discard_local: Option<String>,
    },

    /// Delete every workspace secret and binding in an environment from its network now
    Clear {
        /// Environment to clear
        #[arg(long)]
        env: String,

        /// Confirm without prompting
        #[arg(short = 'y', long)]
        yes: bool,
    },

    /// Manage encryption keys used for secrets
    #[command(subcommand)]
    Key(SecretKeyCommands),
}

#[derive(Subcommand)]
pub enum SecretKeyCommands {
    /// Export a self-contained key bundle and copy it to clipboard
    Export {
        /// Target environment key
        #[arg(long)]
        env: Option<String>,
    },

    /// Import an exported key or passphrase from a prompt or stdin
    Import {
        /// Import a passphrase-derived key
        #[arg(long)]
        passphrase: bool,

        /// Target environment for key import
        #[arg(long)]
        env: Option<String>,
    },
}

pub fn run(ctx: &Ctx, cmd: SecretCommands) -> Result<(), Box<dyn std::error::Error>> {
    let context = crate::commands::project_context::resolve_existing(ctx.config())?;
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(run_async(ctx, cmd, context))
}

fn read_secret_value(prompt: &str) -> Result<String, Box<dyn std::error::Error>> {
    use std::io::{IsTerminal, Read};

    if std::io::stdin().is_terminal() {
        return Ok(secret_value_field(prompt).prompt()?);
    }

    // Non-interactive fallback for CI/piped input.
    let mut value = String::new();
    let bytes = std::io::stdin().read_to_string(&mut value)?;
    if bytes == 0 {
        return Err("No secret value provided on stdin".into());
    }
    let value = value
        .strip_suffix("\r\n")
        .or_else(|| value.strip_suffix('\n'))
        .or_else(|| value.strip_suffix('\r'))
        .unwrap_or(&value)
        .to_string();
    if value.is_empty() {
        return Err("Secret value cannot be empty".into());
    }

    Ok(value)
}

fn secret_value_prompt_hint() -> &'static str {
    "Multiline paste supported."
}

fn secret_value_field(prompt: &str) -> output::TextField<'_> {
    output::TextField::new(prompt)
        .password()
        .with_hint(secret_value_prompt_hint())
}

fn trim_secret_value_prompt() -> &'static str {
    "Value starts or ends with whitespace. Trim it?"
}

fn secret_value_has_surrounding_whitespace(value: &str) -> bool {
    value.trim() != value
}

fn trim_secret_value(value: &str) -> String {
    value.trim().to_string()
}

fn maybe_trim_secret_value(ui: Ui, value: String) -> Result<String, Box<dyn std::error::Error>> {
    if !ui.mode.interactive || !secret_value_has_surrounding_whitespace(&value) {
        return Ok(value);
    }

    let trim = output::confirm(trim_secret_value_prompt(), true)?;
    if trim {
        Ok(trim_secret_value(&value))
    } else {
        Ok(value)
    }
}

pub(crate) fn read_secret_expires_on(
    ui: Ui,
    value: Option<String>,
    prompt: &str,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
    if let Some(value) = value {
        return crate::config::normalize_secret_expires_on(&value).map_err(Into::into);
    }

    if !ui.mode.interactive {
        return Ok(None);
    }

    let raw = secret_expires_on_field(prompt).prompt_validated(|value| {
        crate::config::normalize_secret_expires_on(value)
            .map(|_| ())
            .map_err(|e| e.to_string())
    })?;
    crate::config::normalize_secret_expires_on(&raw).map_err(Into::into)
}

pub(crate) fn secret_expires_on_field(prompt: &str) -> output::TextField<'_> {
    output::TextField::new(prompt)
        .optional()
        .with_empty_completion("never")
        .with_hint(crate::config::secret_expires_on_prompt_hint())
}

async fn run_async(
    ctx: &Ctx,
    cmd: SecretCommands,
    context: crate::commands::project_context::ProjectContext,
) -> Result<(), Box<dyn std::error::Error>> {
    let ui = ctx.ui;
    match cmd {
        SecretCommands::Import { file, yes } => import::import(ui, &context, &file, yes),
        SecretCommands::Bind(args) => edit_binding(ui, &context, args, true),
        SecretCommands::Unbind(args) => edit_binding(ui, &context, args, false),
        SecretCommands::Set {
            name,
            no_bind,
            service,
            env,
            expires_on,
        } => {
            let Some(input) =
                resolve_secret_set_input(ui, &context, env.as_deref(), &name, expires_on)?
            else {
                return Ok(());
            };
            set_secret(ui, &context, &name, input, no_bind, service.as_deref())
        }
        SecretCommands::Rm { name, env, yes } => {
            remove_secret(ui, &context, &name, env.as_deref(), yes).await
        }
        SecretCommands::List => list_secrets(ui, &context).await,
        SecretCommands::Sync {
            env,
            retry_expired,
            discard_local,
        } => {
            sync_secrets(
                ctx,
                &context,
                env.as_deref(),
                retry_expired,
                discard_local.as_deref(),
            )
            .await
        }
        SecretCommands::Clear { env, yes } => clear::clear_secrets(ui, &context, &env, yes).await,
        SecretCommands::Key(SecretKeyCommands::Export { env }) => {
            let env = resolve_secret_environment(ui, &context, env.as_deref(), "Key environment")?;
            export_key(&context, &env).await
        }
        SecretCommands::Key(SecretKeyCommands::Import { passphrase, env }) => {
            import_key(ui, &context, passphrase, env.as_deref()).await
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SecretEnvironmentChoice {
    Existing(String),
    New,
}

struct SecretSetInput {
    secrets: SecretsStore,
    env: String,
    value: String,
    expires_on: Option<String>,
}

fn secret_environment_options(
    tako_config: &crate::config::TakoToml,
    secrets: &crate::config::SecretsStore,
) -> Vec<(String, SecretEnvironmentChoice)> {
    let mut names = BTreeSet::new();
    names.extend(tako_config.get_environment_names());
    names.extend(secrets.environment_names());

    let mut options = Vec::new();
    for default_env in ["development", "production"] {
        names.remove(default_env);
        options.push((
            default_env.to_string(),
            SecretEnvironmentChoice::Existing(default_env.to_string()),
        ));
    }
    options.extend(
        names
            .into_iter()
            .map(|name| (name.clone(), SecretEnvironmentChoice::Existing(name))),
    );
    options.push(("New environment".to_string(), SecretEnvironmentChoice::New));
    options
}

pub(crate) fn resolve_secret_environment(
    ui: Ui,
    context: &crate::commands::project_context::ProjectContext,
    requested: Option<&str>,
    label: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    if let Some(env) = requested {
        crate::config::validate_environment_name(env)?;
        return Ok(env.to_string());
    }

    if !ui.mode.interactive {
        return Err(
            "Missing required environment. Pass --env or run interactively to choose one.".into(),
        );
    }

    let tako_config = crate::config::TakoToml::load_from_file(&context.config_path)?;
    let secrets = crate::config::SecretsStore::load_for_key_recovery(&context.project_dir)?;
    let mut wizard = output::Wizard::new().with_fields(&[("Environment", false), ("Name", true)]);

    let choice = wizard.select(
        "Environment",
        label,
        secret_environment_options(&tako_config, &secrets),
        &[],
        0,
    )?;
    match choice {
        SecretEnvironmentChoice::Existing(env) => Ok(env),
        SecretEnvironmentChoice::New => loop {
            wizard.set_visible("Name", true);
            let name = wizard.input(
                "Name",
                None,
                Some("Use lowercase letters, numbers, and hyphens."),
            )?;
            match crate::config::validate_environment_name(&name) {
                Ok(()) => return Ok(name),
                Err(e) => {
                    output::warning(&e.to_string());
                    wizard.undo_last();
                }
            }
        },
    }
}

fn secret_value_prompt(secrets: &crate::config::SecretsStore, name: &str, env: &str) -> String {
    if secrets.has_workspace_secret(env, name) {
        "Enter new value".to_string()
    } else {
        format!("Enter value for {}", name)
    }
}

fn replace_existing_value_prompt() -> &'static str {
    // CodeQL[rust/cleartext-logging]: confirm prompts are written to stderr, so keep secret names out.
    "Value is already set. Replace it?"
}

fn confirm_secret_override(
    ui: Ui,
    secrets: &crate::config::SecretsStore,
    name: &str,
    env: &str,
) -> Result<bool, Box<dyn std::error::Error>> {
    if !secrets.has_workspace_secret(env, name) || !ui.mode.interactive {
        return Ok(true);
    }

    let confirmed = match output::confirm(replace_existing_value_prompt(), false) {
        Ok(confirmed) => confirmed,
        Err(e) if output::is_wizard_back(&e) => false,
        Err(e) => return Err(e.into()),
    };

    if !confirmed {
        output::operation_cancelled();
    }

    Ok(confirmed)
}

fn read_secret_value_in_wizard(
    wizard: &mut output::Wizard,
    secrets: &crate::config::SecretsStore,
    name: &str,
    env: &str,
    default: Option<&str>,
) -> std::io::Result<String> {
    let prompt = secret_value_prompt(secrets, name, env);
    wizard.text_field_named("Value", secret_value_field(&prompt).default_opt(default))
}

fn read_secret_expires_on_in_wizard(
    wizard: &mut output::Wizard,
) -> std::io::Result<Option<String>> {
    let raw = wizard.text_field_named_validated_with_spinner(
        "Expires",
        secret_expires_on_field("Expires on"),
        |value| {
            crate::config::normalize_secret_expires_on(&value)
                .map(|_| ())
                .map_err(|e| e.to_string())
        },
    )?;
    crate::config::normalize_secret_expires_on(&raw)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string()))
}

fn read_secret_value_and_expires_on_in_wizard(
    wizard: &mut output::Wizard,
    secrets: &crate::config::SecretsStore,
    name: &str,
    env: &str,
    requested_expires_on: Option<Option<String>>,
) -> std::io::Result<(String, Option<String>)> {
    let mut previous_value: Option<String> = None;
    loop {
        let mut value =
            read_secret_value_in_wizard(wizard, secrets, name, env, previous_value.as_deref())?;
        previous_value = Some(value.clone());
        if secret_value_has_surrounding_whitespace(&value) {
            wizard.set_visible("Trim", true);
            match wizard.confirm_default("Trim", trim_secret_value_prompt(), true) {
                Ok(true) => value = trim_secret_value(&value),
                Ok(false) => {}
                Err(e) if output::is_wizard_back(&e) => {
                    wizard.set_visible("Trim", false);
                    continue;
                }
                Err(e) => return Err(e),
            }
        } else {
            wizard.set_visible("Trim", false);
        }
        if let Some(expires_on) = &requested_expires_on {
            return Ok((value, expires_on.clone()));
        }
        match read_secret_expires_on_in_wizard(wizard) {
            Ok(expires_on) => return Ok((value, expires_on)),
            Err(e) if output::is_wizard_back(&e) => {
                wizard.undo_last();
                previous_value = Some(value);
            }
            Err(e) => return Err(e),
        }
    }
}

/// A secret edit for an environment that already has a network, or one named
/// with `--network`, binds its draft to that network and records it. Without
/// either, the draft stays local until the environment's first deploy or sync.
fn record_env_network(
    ui: Ui,
    context: &crate::commands::project_context::ProjectContext,
    env: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    crate::commands::env_network::resolve_if_known(
        ui,
        &context.config_path,
        env,
        crate::commands::env_network::Purpose::Record,
    )?;
    Ok(())
}

fn resolve_secret_set_input(
    ui: Ui,
    context: &crate::commands::project_context::ProjectContext,
    requested_env: Option<&str>,
    name: &str,
    requested_expires_on: Option<String>,
) -> Result<Option<SecretSetInput>, Box<dyn std::error::Error>> {
    let secrets = match requested_env {
        Some(env) => {
            record_env_network(ui, context, env)?;
            context.load_secrets_for_environment(ui, Some(env))?
        }
        None => crate::config::SecretsStore::load_for_key_recovery(&context.project_dir)?,
    };
    let requested_expires_on = requested_expires_on
        .map(|value| crate::config::normalize_secret_expires_on(&value))
        .transpose()?;

    if let Some(env) = requested_env {
        crate::config::validate_environment_name(env)?;
        if !confirm_secret_override(ui, &secrets, name, env)? {
            return Ok(None);
        }
        let prompt = secret_value_prompt(&secrets, name, env);
        if requested_expires_on.is_none() && ui.mode.interactive {
            let value = maybe_trim_secret_value(ui, read_secret_value(&prompt)?)?;
            let expires_on = read_secret_expires_on(ui, None, "Expires on")?;
            return Ok(Some(SecretSetInput {
                secrets,
                env: env.to_string(),
                value,
                expires_on,
            }));
        }
        let expires_on = match requested_expires_on {
            Some(expires_on) => expires_on,
            None => read_secret_expires_on(ui, None, "Expires on")?,
        };
        return Ok(Some(SecretSetInput {
            secrets,
            env: env.to_string(),
            value: maybe_trim_secret_value(ui, read_secret_value(&prompt)?)?,
            expires_on,
        }));
    }

    if !ui.mode.interactive {
        return Err(
            "Missing required environment. Pass --env or run interactively to choose one.".into(),
        );
    }

    let tako_config = crate::config::TakoToml::load_from_file(&context.config_path)?;
    let prompt_for_expires_on = requested_expires_on.is_none();
    let mut wizard = output::Wizard::new().with_fields(&[
        ("Environment", false),
        ("Name", true),
        ("Override", true),
        ("Value", false),
        ("Trim", false),
        ("Expires", false),
    ]);

    'environment: loop {
        wizard.set_visible("Name", false);
        wizard.set_visible("Override", false);
        wizard.set_visible("Value", false);
        wizard.set_visible("Trim", false);
        wizard.set_visible("Expires", false);
        wizard.set_visible("Value", true);
        wizard.set_visible("Expires", prompt_for_expires_on);
        let choice = wizard.select(
            "Environment",
            "Secret environment",
            secret_environment_options(&tako_config, &secrets),
            &[],
            0,
        )?;

        match choice {
            SecretEnvironmentChoice::Existing(env) => {
                record_env_network(ui, context, &env)?;
                let secrets = context.load_secrets_for_environment(ui, Some(&env))?;
                if secrets.has_workspace_secret(&env, name) {
                    wizard.set_visible("Override", true);
                    'override_existing: loop {
                        match wizard.confirm_default(
                            "Override",
                            replace_existing_value_prompt(),
                            false,
                        ) {
                            Ok(true) => {}
                            Ok(false) => {
                                output::operation_cancelled();
                                return Ok(None);
                            }
                            Err(e) if output::is_wizard_back(&e) => {
                                wizard.undo_last();
                                continue 'environment;
                            }
                            Err(e) => return Err(e.into()),
                        }

                        match read_secret_value_and_expires_on_in_wizard(
                            &mut wizard,
                            &secrets,
                            name,
                            &env,
                            requested_expires_on.clone(),
                        ) {
                            Ok((value, expires_on)) => {
                                return Ok(Some(SecretSetInput {
                                    secrets,
                                    env,
                                    value,
                                    expires_on,
                                }));
                            }
                            Err(e) if output::is_wizard_back(&e) => {
                                wizard.undo_last();
                                continue 'override_existing;
                            }
                            Err(e) => return Err(e.into()),
                        }
                    }
                }

                match read_secret_value_and_expires_on_in_wizard(
                    &mut wizard,
                    &secrets,
                    name,
                    &env,
                    requested_expires_on.clone(),
                ) {
                    Ok((value, expires_on)) => {
                        return Ok(Some(SecretSetInput {
                            secrets,
                            env,
                            value,
                            expires_on,
                        }));
                    }
                    Err(e) if output::is_wizard_back(&e) => {
                        wizard.undo_last();
                        continue 'environment;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            SecretEnvironmentChoice::New => {
                wizard.set_visible("Name", true);
                'name: loop {
                    let env = match wizard.input(
                        "Name",
                        None,
                        Some("Use lowercase letters, numbers, and hyphens."),
                    ) {
                        Ok(env) => env,
                        Err(e) if output::is_wizard_back(&e) => {
                            wizard.undo_last();
                            continue 'environment;
                        }
                        Err(e) => return Err(e.into()),
                    };

                    if let Err(e) = crate::config::validate_environment_name(&env) {
                        output::warning(&e.to_string());
                        wizard.undo_last();
                        continue 'name;
                    }

                    record_env_network(ui, context, &env)?;
                    let secrets = context.load_secrets_for_environment(ui, Some(&env))?;
                    if secrets.has_workspace_secret(&env, name) {
                        wizard.set_visible("Override", true);
                        'override_new: loop {
                            match wizard.confirm_default(
                                "Override",
                                replace_existing_value_prompt(),
                                false,
                            ) {
                                Ok(true) => {}
                                Ok(false) => {
                                    output::operation_cancelled();
                                    return Ok(None);
                                }
                                Err(e) if output::is_wizard_back(&e) => {
                                    wizard.undo_last();
                                    continue 'name;
                                }
                                Err(e) => return Err(e.into()),
                            }

                            match read_secret_value_and_expires_on_in_wizard(
                                &mut wizard,
                                &secrets,
                                name,
                                &env,
                                requested_expires_on.clone(),
                            ) {
                                Ok((value, expires_on)) => {
                                    return Ok(Some(SecretSetInput {
                                        secrets,
                                        env,
                                        value,
                                        expires_on,
                                    }));
                                }
                                Err(e) if output::is_wizard_back(&e) => {
                                    wizard.undo_last();
                                    continue 'override_new;
                                }
                                Err(e) => return Err(e.into()),
                            }
                        }
                    }

                    match read_secret_value_and_expires_on_in_wizard(
                        &mut wizard,
                        &secrets,
                        name,
                        &env,
                        requested_expires_on.clone(),
                    ) {
                        Ok((value, expires_on)) => {
                            return Ok(Some(SecretSetInput {
                                secrets,
                                env,
                                value,
                                expires_on,
                            }));
                        }
                        Err(e) if output::is_wizard_back(&e) => {
                            wizard.undo_last();
                            continue 'name;
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
            }
        }
    }
}

fn edit_binding(
    ui: Ui,
    context: &crate::commands::project_context::ProjectContext,
    args: BindingArgs,
    grant: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = resolve_secret_environment(ui, context, args.env.as_deref(), "Secret environment")?;
    record_env_network(ui, context, &env)?;
    let current = sync::resolve_app_name(&context.config_path)?;
    let target = args.project.as_deref().unwrap_or(&current);
    let mut store = context.load_secrets_for_environment(ui, Some(&env))?;
    if !store.has_workspace_secret(&env, &args.name) {
        return Err(format!(
            "{} is missing in {env}. Run 'tako secret sync --env {env}' to pull workspace secrets.",
            args.name
        )
        .into());
    }
    let values = store.environments.get_mut(&env).unwrap();
    let b = values.bindings.entry(args.name.clone()).or_default();
    if grant {
        b.bind(target, args.service.as_deref())?;
    } else {
        b.unbind(target, args.service.as_deref())?;
    }
    values.project_values(&current);
    let targets = values.targets(&args.name);
    store.save_to_dir(&context.project_dir)?;
    refresh_generated_files_after_secret_change(
        &context.project_dir,
        &context.config_path,
        Some(&env),
    );
    output::success(&format!(
        "{} in {env} → {targets}. Publish with 'tako secret sync --env {env}'.",
        args.name
    ));
    Ok(())
}

fn set_secret(
    ui: Ui,
    context: &crate::commands::project_context::ProjectContext,
    name: &str,
    input: SecretSetInput,
    no_bind: bool,
    service: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::crypto::encrypt;

    let SecretSetInput {
        mut secrets,
        ref env,
        ref value,
        expires_on,
    } = input;
    tako_core::bootstrap::validate_secret(name, value)?;
    secrets.ensure_env_key_id(env)?;

    let exists = secrets.has_workspace_secret(env, name);

    // Get or create the local encryption key only after the value prompt
    // succeeds, so cancelled wizards do not touch local state or key files.
    let key = load_or_create_key_for_set(ui, env, &secrets, Some(&context.project_dir))?;

    // Encrypt and store
    let encrypted = encrypt(value, &key)?;
    let project = sync::resolve_app_name(&context.config_path)?;
    secrets.set_with_expires_on(env, name, encrypted, expires_on)?;
    let values = secrets.environments.get_mut(env).unwrap();
    let binding = values.bindings.entry(name.into()).or_default();
    if !exists && !no_bind {
        binding.bind(&project, service)?;
    }
    if exists
        && let Some(service) = service
        && !binding
            .services(&project)
            .is_some_and(|set| set.contains(service))
    {
        return Err(format!("Rotation preserves existing bindings. Use 'tako secret bind {name} --service {service} --env {env}' to change access.").into());
    }
    values.project_values(&project);
    let targets = values.targets(name);
    secrets.save_to_dir(&context.project_dir)?;
    refresh_generated_files_after_secret_change(
        &context.project_dir,
        &context.config_path,
        Some(env),
    );

    if exists {
        output::success(&format!(
            "Updated {} in {} → {targets}",
            output::strong(name),
            output::strong(env)
        ));
    } else {
        output::success(&format!(
            "Set {} in {} → {targets}",
            output::strong(name),
            output::strong(env)
        ));
    }

    Ok(())
}

async fn remove_secret(
    ui: Ui,
    context: &crate::commands::project_context::ProjectContext,
    name: &str,
    env: Option<&str>,
    assume_yes: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if !assume_yes && ui.mode.json {
        return Err("Pass --yes to remove a secret non-interactively.".into());
    }
    if let Some(env) = env {
        record_env_network(ui, context, env)?;
    }
    let mut secrets = context.load_secrets_for_environment(ui, env)?;

    let impact = secrets
        .environments
        .iter()
        .filter(|(e, v)| env.is_none_or(|x| x == *e) && v.names().any(|n| n == name))
        .map(|(e, v)| format!("{e} → {}", v.targets(name)))
        .collect::<Vec<_>>()
        .join("; ");
    if let Some(env) = env {
        // Remove from specific environment
        if !secrets.has_workspace_secret(env, name) {
            return Err(format!("Secret '{}' not found in environment '{}'", name, env).into());
        }

        let confirm = assume_yes
            || crate::output::confirm(
                &format!(
                    "Delete workspace secret {} in {} and all bindings ({impact})?",
                    output::strong(name),
                    output::strong(env)
                ),
                false,
            )?;

        if !confirm {
            output::operation_cancelled();
            return Ok(());
        }

        secrets.remove(env, name)?;
        output::success(&format!(
            "Removed secret {} from environment {}",
            output::strong(name),
            output::strong(env)
        ));
    } else {
        // Remove from all environments
        let confirm = assume_yes
            || crate::output::confirm(
                &format!(
                    "Delete workspace secret {} and ALL bindings across environments ({impact})?",
                    output::strong(name)
                ),
                false,
            )?;

        if !confirm {
            output::operation_cancelled();
            return Ok(());
        }

        let removed_from = secrets.remove_all(name)?;
        output::success(&format!(
            "Removed secret {} from environments: {}",
            output::strong(name),
            removed_from.join(", ")
        ));
    }

    secrets.save_to_dir(&context.project_dir)?;
    refresh_generated_files_after_secret_change(&context.project_dir, &context.config_path, env);

    Ok(())
}
