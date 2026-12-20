use clap::Subcommand;
use std::collections::HashMap;
use std::path::Path;

use base64::Engine;

use crate::config::{
    BUILTIN_LOCAL_STORAGE_RESOURCE_NAME, EncryptedStorageCredentials, StorageResourceConfig,
    TakoToml, validate_storage_name,
};
use crate::context::Ctx;
use crate::output;

#[derive(Subcommand)]
pub enum StorageCommands {
    /// Attach a storage resource to this app
    Add {
        /// App storage binding name, e.g. uploads
        name: String,
        /// Environment to attach storage for
        #[arg(long, default_value = "production")]
        env: String,
        /// Backing storage resource name. Defaults to the binding name.
        #[arg(long)]
        resource: Option<String>,
        /// Storage provider
        #[arg(long, default_value = "s3")]
        provider: StorageProviderArg,
        /// Bucket name
        #[arg(long)]
        bucket: Option<String>,
        /// S3-compatible endpoint, e.g. https://s3.amazonaws.com or https://<account>.r2.cloudflarestorage.com
        #[arg(long)]
        endpoint: Option<String>,
        /// Region. Use auto for R2.
        #[arg(long)]
        region: Option<String>,
        /// Access key id. Prompted when omitted.
        #[arg(long)]
        access_key_id: Option<String>,
        /// Secret access key. Prompted when omitted.
        #[arg(long)]
        secret_access_key: Option<String>,
        /// Optional expiry date for S3 credentials. Use YYYY-MM-DD or "in 30 days".
        #[arg(long)]
        expires_on: Option<String>,
        /// Use path-style bucket URLs instead of virtual-hosted bucket URLs
        #[arg(long)]
        force_path_style: bool,
        /// Public origin/base URL for public object URLs
        #[arg(long)]
        public_base_url: Option<String>,
    },

    /// Set S3 credentials for a storage resource without adding an app binding
    Credentials {
        /// Storage resource name from [storages.<resource>]
        resource: String,
        /// Environment to set credentials for
        #[arg(long, default_value = "production")]
        env: String,
        /// Access key id. Prompted when omitted.
        #[arg(long)]
        access_key_id: Option<String>,
        /// Secret access key. Prompted when omitted.
        #[arg(long)]
        secret_access_key: Option<String>,
        /// Optional expiry date for S3 credentials. Use YYYY-MM-DD or "in 30 days".
        #[arg(long)]
        expires_on: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum StorageProviderArg {
    Local,
    S3,
}

pub fn run(ctx: &Ctx, cmd: StorageCommands) -> Result<(), Box<dyn std::error::Error>> {
    let context = crate::commands::project_context::resolve_existing(ctx.config())?;
    match cmd {
        StorageCommands::Add {
            name,
            env,
            resource,
            provider,
            bucket,
            endpoint,
            region,
            access_key_id,
            secret_access_key,
            expires_on,
            force_path_style,
            public_base_url,
        } => add_storage(StorageAddInput {
            ui: ctx.ui,
            project_dir: &context.project_dir,
            config_path: &context.config_path,
            name,
            env,
            resource,
            provider,
            bucket,
            endpoint,
            region,
            access_key_id,
            secret_access_key,
            expires_on,
            force_path_style,
            public_base_url,
        }),
        StorageCommands::Credentials {
            resource,
            env,
            access_key_id,
            secret_access_key,
            expires_on,
        } => set_storage_credentials(StorageCredentialsInput {
            ui: ctx.ui,
            project_dir: &context.project_dir,
            config_path: &context.config_path,
            resource,
            env,
            access_key_id,
            secret_access_key,
            expires_on,
        }),
    }
}

struct StorageAddInput<'a> {
    ui: crate::context::Ui,
    project_dir: &'a Path,
    config_path: &'a Path,
    name: String,
    env: String,
    resource: Option<String>,
    provider: StorageProviderArg,
    bucket: Option<String>,
    endpoint: Option<String>,
    region: Option<String>,
    access_key_id: Option<String>,
    secret_access_key: Option<String>,
    expires_on: Option<String>,
    force_path_style: bool,
    public_base_url: Option<String>,
}

struct StorageCredentialsInput<'a> {
    ui: crate::context::Ui,
    project_dir: &'a Path,
    config_path: &'a Path,
    resource: String,
    env: String,
    access_key_id: Option<String>,
    secret_access_key: Option<String>,
    expires_on: Option<String>,
}

fn add_storage(input: StorageAddInput<'_>) -> Result<(), Box<dyn std::error::Error>> {
    crate::config::validate_environment_name(&input.env)?;
    validate_storage_name(&input.name)?;
    let resource_name;
    let resource = match input.provider {
        StorageProviderArg::Local => {
            if let Some(resource) = input.resource.as_deref()
                && resource != BUILTIN_LOCAL_STORAGE_RESOURCE_NAME
            {
                return Err("Local storage uses the built-in resource name 'local'.".into());
            }
            if input.bucket.is_some()
                || input.endpoint.is_some()
                || input.region.is_some()
                || input.access_key_id.is_some()
                || input.secret_access_key.is_some()
                || input.expires_on.is_some()
                || input.force_path_style
                || input.public_base_url.is_some()
            {
                return Err("S3 storage options cannot be used with local storage.".into());
            }
            resource_name = BUILTIN_LOCAL_STORAGE_RESOURCE_NAME;
            None
        }
        StorageProviderArg::S3 => {
            resource_name = input.resource.as_deref().unwrap_or(&input.name);
            validate_storage_name(resource_name)?;
            if let Some(public_base_url) = &input.public_base_url {
                validate_endpoint(public_base_url)?;
            }
            let bucket = required_option(input.bucket, "Bucket")?;
            let endpoint = required_option(input.endpoint, "Endpoint")?;
            validate_endpoint(&endpoint)?;
            Some(StorageResourceConfig {
                provider: tako_core::StorageProvider::S3,
                bucket: Some(bucket),
                endpoint: Some(trim_trailing_slash(&endpoint)),
                region: Some(input.region.unwrap_or_else(|| "auto".to_string())),
                force_path_style: input.force_path_style,
                public_base_url: input
                    .public_base_url
                    .map(|value| trim_trailing_slash(&value)),
            })
        }
    };

    TakoToml::upsert_storage_binding_in_file(
        input.config_path,
        &input.env,
        &input.name,
        resource_name,
        resource.as_ref(),
    )?;

    if matches!(input.provider, StorageProviderArg::S3) {
        write_storage_credentials(
            &TakoToml::load_from_file(input.config_path)?,
            StorageCredentialsInput {
                ui: input.ui,
                project_dir: input.project_dir,
                config_path: input.config_path,
                env: input.env.clone(),
                resource: resource_name.to_owned(),
                access_key_id: input.access_key_id,
                secret_access_key: input.secret_access_key,
                expires_on: input.expires_on,
            },
        )?;
    }

    output::success(&format!(
        "Attached storage {} to {}.",
        output::strong(&input.name),
        output::strong(&input.env)
    ));
    output::hint("Deploy to sync the storage binding to your server.");
    Ok(())
}

fn set_storage_credentials(
    input: StorageCredentialsInput<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    crate::config::validate_environment_name(&input.env)?;
    validate_storage_name(&input.resource)?;

    let config = TakoToml::load_from_file(input.config_path)?;
    let resource = config.storages.get(&input.resource).ok_or_else(|| {
        format!(
            "Storage resource '{}' is not declared in tako.toml.",
            input.resource
        )
    })?;
    if resource.provider != tako_core::StorageProvider::S3 {
        return Err("Only S3-compatible storage resources use credentials.".into());
    }

    let message = format!(
        "Updated storage credentials {} for {}.",
        output::strong(&input.resource),
        output::strong(&input.env)
    );
    write_storage_credentials(&config, input)?;
    output::success(&message);
    output::hint("Deploy to sync the storage credentials to your server.");
    Ok(())
}

fn write_storage_credentials(
    config: &TakoToml,
    input: StorageCredentialsInput<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    let StorageCredentialsInput {
        ui,
        project_dir,
        ref env,
        ref resource,
        access_key_id,
        secret_access_key,
        expires_on,
        ..
    } = input;
    let mut secrets = crate::config::SecretsStore::load_for_environment(project_dir, config, env)?;
    secrets.ensure_env_key_id(env)?;
    let key =
        crate::commands::secret::load_or_create_key_for_set(ui, env, &secrets, Some(project_dir))?;

    let access_key_id = read_storage_credential(access_key_id, "Access key id")?;
    let secret_access_key = read_storage_credential(secret_access_key, "Secret access key")?;
    let expires_on = crate::commands::secret::read_secret_expires_on(ui, expires_on, "Expires on")?;

    secrets.set_storage_credentials(
        env,
        resource,
        EncryptedStorageCredentials::new(
            crate::crypto::encrypt(&access_key_id, &key)?,
            crate::crypto::encrypt(&secret_access_key, &key)?,
            expires_on,
        ),
    )?;
    secrets.save_to_dir(project_dir)?;
    Ok(())
}

fn required_option(
    value: Option<String>,
    label: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    match value {
        Some(value) if !value.trim().is_empty() => Ok(value),
        _ => Err(format!("{label} is required for S3 storage.").into()),
    }
}

fn read_storage_credential(
    value: Option<String>,
    prompt: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    if let Some(value) = value
        && !value.trim().is_empty()
    {
        return Ok(value);
    }
    let value = crate::output::password_field(prompt)?;
    if value.trim().is_empty() {
        return Err(format!("{prompt} cannot be empty.").into());
    }
    Ok(value)
}

fn validate_endpoint(endpoint: &str) -> Result<(), Box<dyn std::error::Error>> {
    let url = reqwest::Url::parse(endpoint)?;
    if url.scheme() != "https" {
        return Err("Storage endpoints must use https.".into());
    }
    if url.host_str().is_none() {
        return Err("Storage endpoint must include a host.".into());
    }
    Ok(())
}

fn trim_trailing_slash(value: &str) -> String {
    value.trim_end_matches('/').to_string()
}

/// An environment's storage bindings for a deploy: S3 bindings name their
/// resource and carry no access keys, which the server fills in.
pub(crate) fn plain_storage_bindings(
    env: &str,
    config: &TakoToml,
) -> Result<HashMap<String, tako_core::StorageBinding>, Box<dyn std::error::Error>> {
    let Some(env_config) = config.envs.get(env) else {
        return Ok(HashMap::new());
    };
    let mut bindings = HashMap::new();
    for (binding_name, resource_name) in &env_config.storages {
        let Some(resource) = config.storage_resource_for_env(env, resource_name) else {
            return Err(format!(
                "Storage binding '{binding_name}' references missing resource '{resource_name}'."
            )
            .into());
        };
        let binding = match resource.provider {
            tako_core::StorageProvider::Local => local_storage_binding(resource_name)?,
            tako_core::StorageProvider::S3 => plain_s3_storage_binding(resource_name, &resource),
        };
        bindings.insert(binding_name.clone(), binding);
    }
    Ok(bindings)
}

fn local_storage_binding(
    resource_name: &str,
) -> Result<tako_core::StorageBinding, Box<dyn std::error::Error>> {
    Ok(tako_core::StorageBinding {
        provider: tako_core::StorageProvider::Local,
        resource: None,
        bucket: None,
        endpoint: None,
        region: None,
        access_key_id: None,
        secret_access_key: None,
        force_path_style: false,
        public_base_url: None,
        path: Some(format!("storage/{resource_name}")),
        signing_key: Some(generate_local_storage_signing_key()?),
    })
}

/// An S3 binding without its access keys.
pub(crate) fn plain_s3_storage_binding(
    resource_name: &str,
    resource: &StorageResourceConfig,
) -> tako_core::StorageBinding {
    tako_core::StorageBinding {
        provider: tako_core::StorageProvider::S3,
        resource: Some(resource_name.to_string()),
        bucket: resource.bucket.clone(),
        endpoint: resource.endpoint.clone(),
        region: resource.region.clone(),
        access_key_id: None,
        secret_access_key: None,
        force_path_style: resource.force_path_style,
        public_base_url: resource.public_base_url.clone(),
        path: None,
        signing_key: None,
    }
}

pub(crate) fn decrypt_storage_bindings(
    env: &str,
    config: &TakoToml,
    secrets: &crate::config::SecretsStore,
    usage_path: Option<&Path>,
) -> Result<HashMap<String, tako_core::StorageBinding>, Box<dyn std::error::Error>> {
    let Some(env_config) = config.envs.get(env) else {
        return Ok(HashMap::new());
    };

    let mut decrypted = HashMap::new();
    let mut key_cache: Option<crate::crypto::EncryptionKey> = None;
    for (binding_name, resource_name) in &env_config.storages {
        let Some(resource) = config.storage_resource_for_env(env, resource_name) else {
            return Err(format!(
                "Storage binding '{binding_name}' references missing resource '{resource_name}'."
            )
            .into());
        };
        let binding = match resource.provider {
            tako_core::StorageProvider::Local => local_storage_binding(resource_name)?,
            tako_core::StorageProvider::S3 => decrypt_s3_storage_binding(
                env,
                resource_name,
                &resource,
                secrets,
                usage_path,
                &mut key_cache,
            )?,
        };
        decrypted.insert(binding_name.clone(), binding);
    }
    Ok(decrypted)
}

fn decrypt_s3_storage_binding(
    env: &str,
    resource_name: &str,
    resource: &StorageResourceConfig,
    secrets: &crate::config::SecretsStore,
    usage_path: Option<&Path>,
    key_cache: &mut Option<crate::crypto::EncryptionKey>,
) -> Result<tako_core::StorageBinding, Box<dyn std::error::Error>> {
    let encrypted = secrets
        .get_storage_credentials(env, resource_name)
        .ok_or_else(|| {
            format!(
                "Missing storage credentials for resource '{resource_name}' in environment '{env}'."
            )
        })?;
    let key = match key_cache {
        Some(key) => key.clone(),
        None => {
            let loaded = crate::commands::secret::load_secret_key(env, secrets, usage_path)?;
            *key_cache = Some(loaded.clone());
            loaded
        }
    };
    let mut binding = plain_s3_storage_binding(resource_name, resource);
    binding.access_key_id = Some(crate::crypto::decrypt(
        &encrypted.access_key_id.value,
        &key,
    )?);
    binding.secret_access_key = Some(crate::crypto::decrypt(
        &encrypted.secret_access_key.value,
        &key,
    )?);
    Ok(binding)
}

/// The storage resource that receives a database's backups, and the
/// setting that names it: `[db.<name>].backup`, else the
/// environment's `backup.storage`.
pub(crate) fn database_backup_setting(
    config: &TakoToml,
    env: &str,
    database_name: &str,
) -> Option<(String, String)> {
    if let Some(backup) = config
        .databases
        .get(database_name)
        .and_then(|database| database.backup.clone())
    {
        return Some((backup, format!("[db.{database_name}].backup")));
    }
    if let Some(backup) = config
        .kv
        .get(database_name)
        .and_then(|store| store.backup.clone())
    {
        return Some((backup, format!("[kv.{database_name}].backup")));
    }
    let storage = config.envs.get(env)?.backup.as_ref()?.storage.clone();
    Some((storage, format!("[envs.{env}].backup.storage")))
}

pub(crate) fn decrypt_database_backup_storage(
    env: &str,
    config: &TakoToml,
    database_name: &str,
    secrets: &crate::config::SecretsStore,
    usage_path: Option<&Path>,
) -> Result<Option<tako_core::StorageBinding>, Box<dyn std::error::Error>> {
    let Some((resource_name, setting)) = database_backup_setting(config, env, database_name) else {
        return Ok(None);
    };
    let resource = config
        .storages
        .get(&resource_name)
        .ok_or_else(|| format!("{setting} references missing storage '{resource_name}'"))?;
    if resource.provider != tako_core::StorageProvider::S3 || resource.public_base_url.is_some() {
        return Err(format!(
            "{setting} storage '{resource_name}' must be private S3-compatible storage"
        )
        .into());
    }
    let mut key_cache = None;
    let mut binding = decrypt_s3_storage_binding(
        env,
        &resource_name,
        resource,
        secrets,
        usage_path,
        &mut key_cache,
    )?;
    binding.public_base_url = None;
    Ok(Some(binding))
}

fn generate_local_storage_signing_key() -> Result<String, getrandom::Error> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes)?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn with_temp_tako_home<T>(f: impl FnOnce() -> T) -> T {
        let _lock = crate::paths::test_tako_home_env_lock();
        let home = tempfile::TempDir::new().unwrap();
        let previous = std::env::var_os("TAKO_HOME");
        unsafe {
            std::env::set_var("TAKO_HOME", home.path());
        }

        struct ResetEnv(Option<OsString>);
        impl Drop for ResetEnv {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => unsafe { std::env::set_var("TAKO_HOME", value) },
                    None => unsafe { std::env::remove_var("TAKO_HOME") },
                }
            }
        }

        let _reset = ResetEnv(previous);
        f()
    }

    #[test]
    fn add_local_storage_writes_builtin_local_binding_without_resource_table() {
        let temp = tempfile::TempDir::new().unwrap();
        let config_path = temp.path().join("tako.toml");
        std::fs::write(&config_path, "name = \"demo\"\n").unwrap();

        add_storage(StorageAddInput {
            ui: Default::default(),
            project_dir: temp.path(),
            config_path: &config_path,
            name: "uploads".to_string(),
            env: "production".to_string(),
            resource: None,
            provider: StorageProviderArg::Local,
            bucket: None,
            endpoint: None,
            region: None,
            access_key_id: None,
            secret_access_key: None,
            expires_on: None,
            force_path_style: false,
            public_base_url: None,
        })
        .unwrap();

        let contents = std::fs::read_to_string(config_path).unwrap();
        assert!(contents.contains("[envs.production.storages]"));
        assert!(contents.contains("uploads = \"local\""));
        assert!(!contents.contains("[storages.local]"));
    }

    #[test]
    fn add_local_storage_rejects_custom_resource_name() {
        let temp = tempfile::TempDir::new().unwrap();
        let config_path = temp.path().join("tako.toml");
        std::fs::write(&config_path, "name = \"demo\"\n").unwrap();

        let err = add_storage(StorageAddInput {
            ui: Default::default(),
            project_dir: temp.path(),
            config_path: &config_path,
            name: "uploads".to_string(),
            env: "production".to_string(),
            resource: Some("cache".to_string()),
            provider: StorageProviderArg::Local,
            bucket: None,
            endpoint: None,
            region: None,
            access_key_id: None,
            secret_access_key: None,
            expires_on: None,
            force_path_style: false,
            public_base_url: None,
        })
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("Local storage uses the built-in resource name 'local'"),
            "{err}"
        );
    }

    #[test]
    fn set_storage_credentials_writes_secret_without_app_binding() {
        with_temp_tako_home(|| {
            let temp = tempfile::TempDir::new().unwrap();
            let config_path = temp.path().join("tako.toml");
            std::fs::write(
                &config_path,
                r#"
name = "demo"

[storages.backups]
provider = "s3"
bucket = "demo-backups"
endpoint = "https://s3.example.com"
region = "us-east-1"

[envs.production]
route = "demo.example.com"
backup = { storage = "backups" }
"#,
            )
            .unwrap();

            set_storage_credentials(StorageCredentialsInput {
                ui: Default::default(),
                project_dir: temp.path(),
                config_path: &config_path,
                resource: "backups".to_string(),
                env: "production".to_string(),
                access_key_id: Some("key-id".to_string()),
                secret_access_key: Some("secret".to_string()),
                expires_on: Some("2099-01-01".to_string()),
            })
            .unwrap();

            let config = TakoToml::load_from_file(&config_path).unwrap();
            assert!(config.envs["production"].storages.is_empty());
            assert_eq!(
                config.envs["production"]
                    .backup
                    .as_ref()
                    .map(|backup| backup.storage.as_str()),
                Some("backups")
            );

            let secrets = crate::config::SecretsStore::load_from_dir(temp.path()).unwrap();
            let credentials = secrets
                .get_storage_credentials("production", "backups")
                .expect("backup storage credentials");
            assert_eq!(
                credentials.access_key_id.expires_on.as_deref(),
                Some("2099-01-01")
            );
        });
    }

    #[test]
    fn set_storage_credentials_rejects_missing_resource() {
        with_temp_tako_home(|| {
            let temp = tempfile::TempDir::new().unwrap();
            let config_path = temp.path().join("tako.toml");
            std::fs::write(
                &config_path,
                r#"
name = "demo"

[envs.production]
route = "demo.example.com"
"#,
            )
            .unwrap();

            let err = set_storage_credentials(StorageCredentialsInput {
                ui: Default::default(),
                project_dir: temp.path(),
                config_path: &config_path,
                resource: "backups".to_string(),
                env: "production".to_string(),
                access_key_id: Some("key-id".to_string()),
                secret_access_key: Some("secret".to_string()),
                expires_on: None,
            })
            .unwrap_err();

            assert!(
                err.to_string()
                    .contains("Storage resource 'backups' is not declared"),
                "{err}"
            );
        });
    }
}
