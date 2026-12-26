//! Only the CLI opens a Console transfer and writes it to a local draft.
//! The recovery key is never a command line argument or part of the file.
use super::*;
use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use tako_network::shared::SecretBindings;
use zeroize::Zeroizing;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Bundle {
    network: tako_network::NetworkId,
    environment: String,
    name: String,
    bindings: SecretBindings,
    ciphertext: String,
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

impl Bundle {
    fn open(&self, recovery: &str) -> Result<Zeroizing<String>> {
        self.bindings.validate()?;
        let key = Zeroizing::new(STANDARD.decode(recovery.trim())?);
        if key.len() != 32 {
            return Err("Invalid recovery key".into());
        }
        let cipher = Aes256Gcm::new_from_slice(&key).map_err(|_| "Invalid recovery key")?;
        let data = STANDARD.decode(&self.ciphertext)?;
        if data.len() < 29 {
            return Err("Invalid secret envelope".into());
        }
        let nonce = Nonce::try_from(&data[..12]).map_err(|_| "Invalid secret envelope")?;
        let aad = serde_json::to_vec(&(
            "tako/secret-import",
            &self.network,
            &self.environment,
            &self.name,
            &self.bindings,
        ))?;
        let plaintext = cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: &data[12..],
                    aad: &aad,
                },
            )
            .map_err(|_| "The recovery key is incorrect or the bundle changed")?;
        let text =
            Zeroizing::new(String::from_utf8(plaintext).map_err(|_| "Invalid text in bundle")?);
        tako_core::bootstrap::validate_secret(&self.name, &text)?;
        Ok(text)
    }
}

pub(super) fn import(
    ui: Ui,
    context: &crate::commands::project_context::ProjectContext,
    file: &Path,
    yes: bool,
) -> Result<()> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(file)?
        .take(262145)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 262144 {
        return Err("Secret bundle exceeds 256 KiB".into());
    }
    let bundle: Bundle = serde_json::from_slice(&bytes)?;
    let env = &bundle.environment;
    let name = &bundle.name;
    let project = sync::resolve_app_name(&context.config_path)?;
    let _: tako_network::ProjectEnv = format!("{project}/{env}").parse()?;
    if tako_network::shared::secret_name(name)? != *name {
        return Err("Expected an uppercase secret name".into());
    }
    record_env_network(ui, context, env)?;
    let network =
        crate::commands::env_network::resolved(env).ok_or("Select the workspace network first")?;
    if network.id != bundle.network.to_string() {
        return Err("The bundle belongs to a different workspace network".into());
    }
    if !yes && !ui.mode.interactive {
        return Err("Review the export and pass --yes to import non-interactively".into());
    }
    let recovery = Zeroizing::new(read_secret_value("Console recovery key")?);
    let value = bundle.open(&recovery)?;
    let mut store = context.load_secrets_for_environment(ui, Some(env))?;
    store.ensure_env_key_id(env)?;
    let existing = store.environments.get(env).unwrap();
    let expiry = existing
        .app
        .get(name)
        .or_else(|| existing.workspace.get(name))
        .and_then(|v| v.expires_on.clone());
    let values = store.environments.get_mut(env).unwrap();
    values.bindings.insert(name.clone(), bundle.bindings);
    let targets = values.targets(name);
    if !yes
        && !output::confirm(
            &format!(
                "Import {name} in {env} and replace its value and all bindings with {targets}?"
            ),
            false,
        )?
    {
        output::operation_cancelled();
        return Ok(());
    }
    let key = load_or_create_key_for_set(ui, env, &store, Some(&context.project_dir))?;
    store.set_with_expires_on(env, name, crate::crypto::encrypt(&value, &key)?, expiry)?;
    store
        .environments
        .get_mut(env)
        .unwrap()
        .project_values(&project);
    store.save_to_dir(&context.project_dir)?;
    refresh_generated_files_after_secret_change(
        &context.project_dir,
        &context.config_path,
        Some(env),
    );
    output::success(&format!(
        "Imported {name} in {env} → {targets}. Publish with 'tako secret sync --env {env}'."
    ));
    Ok(())
}

#[test]
fn opens_console_export_and_authenticates_bindings() {
    let mut bundle:Bundle=serde_json::from_str(r#"{"network":"11111111111111111111111111111111","environment":"production","name":"TEST_KEY","bindings":{"shop":["api"],"tools":[]},"ciphertext":"8FgwGjOD3/M/03Ba8DF4Kh1z8OPqCA8GFlF7Zm1ZR3HmgXs="}"#).unwrap();
    let key = STANDARD.encode([b'a'; 32]);
    assert_eq!(bundle.open(&key).unwrap().as_str(), "fixture");
    bundle.bindings.bind("other", None).unwrap();
    assert!(bundle.open(&key).is_err());
}
