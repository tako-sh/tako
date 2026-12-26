//! App secrets are ordinary process environment variables. SDKs use the
//! sorted names in the bootstrap to expose only declared secrets, alongside
//! internal authentication and storage, database and KV bindings.

use std::collections::HashMap;

use crate::database::{DatabaseConnection, KvConnection};
use crate::storage::StorageBinding;

/// SDK metadata consumed at startup.
pub const TAKO_BOOTSTRAP_DATA_ENV: &str = "TAKO_BOOTSTRAP_DATA";

/// Keep inline envelopes below both the inline transport limit and
/// Linux's per-string execve limit. SDKs recognize only this exact marker.
pub const CONTAINER_BOOTSTRAP_INLINE_LIMIT: usize = 60 * 1024;
pub const CONTAINER_BOOTSTRAP_PATH: &str = "/run/tako-bootstrap.json";
pub const CONTAINER_BOOTSTRAP_MARKER: &str = "file:/run/tako-bootstrap.json";

/// The per-process bindings carried by a bootstrap envelope.
#[derive(Clone, Copy)]
pub struct Bindings<'a> {
    pub secrets: &'a HashMap<String, String>,
    pub storages: &'a HashMap<String, StorageBinding>,
    pub databases: &'a HashMap<String, DatabaseConnection>,
    pub kv: &'a HashMap<String, KvConnection>,
}

/// Reject values that cannot be passed faithfully through exec, names that
/// control the launcher, and common framework prefixes published to browsers.
pub fn validate_secret(name: &str, value: &str) -> Result<(), String> {
    if name.len() > 128
        || !name.starts_with(|c: char| c.is_ascii_uppercase() || c == '_')
        || !name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err("Invalid app secret name. Use uppercase letters, digits and underscores, starting with a letter or underscore.".into());
    }
    if [
        "TAKO_",
        "LD_",
        "DYLD_",
        "NEXT_PUBLIC_",
        "VITE_",
        "PUBLIC_",
        "NUXT_PUBLIC_",
        "REACT_APP_",
        "EXPO_PUBLIC_",
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix))
        || matches!(
            name,
            "ENV"
                | "HOST"
                | "PORT"
                | "PATH"
                | "HOME"
                | "NODE_ENV"
                | "NODE_OPTIONS"
                | "NODE_PATH"
                | "BUN_OPTIONS"
                | "BASH_ENV"
                | "PYTHONPATH"
                | "PYTHONHOME"
                | "RUBYOPT"
                | "PERL5OPT"
        )
    {
        return Err(format!(
            "Rename secret '{name}'. This environment variable is reserved for the runtime or public client code."
        ));
    }
    if value.contains('\0') || name.len() + value.len() + 2 > 128 * 1024 {
        return Err(format!(
            "Secret '{name}' must fit in a 128 KiB environment entry and contain no NUL bytes."
        ));
    }
    Ok(())
}

/// In an encrypted deployment snapshot a service-qualified key contains
/// a slash, which is illegal in both secret and Compose service names.
/// Never forward these keys into project processes or interpolation.
pub fn project_secrets(snapshot: &HashMap<String, String>) -> HashMap<String, String> {
    snapshot
        .iter()
        .filter(|(k, _)| !k.contains('/'))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}
pub fn validate_snapshot(snapshot: &HashMap<String, String>) -> Result<(), String> {
    for (key, value) in snapshot {
        validate_secret(
            key.split_once('/').map_or(key.as_str(), |(_, name)| name),
            value,
        )?;
    }
    Ok(())
}

pub fn validate_secrets(secrets: &HashMap<String, String>) -> Result<(), String> {
    for (name, value) in secrets {
        validate_secret(name, value)?;
    }
    Ok(())
}

/// Beside the ordinary environment, SDK processes get a single metadata
/// variable. App secret values never appear a second time in the JSON.
pub fn apply(
    env: &mut HashMap<String, String>,
    token: &str,
    bindings: Bindings<'_>,
) -> Result<(), String> {
    validate_secrets(bindings.secrets)?;
    env.extend(bindings.secrets.clone());
    env.insert(
        TAKO_BOOTSTRAP_DATA_ENV.into(),
        envelope_string(token, bindings),
    );
    Ok(())
}

pub fn envelope_string(token: &str, bindings: Bindings<'_>) -> String {
    let mut names: Vec<_> = bindings.secrets.keys().collect();
    names.sort_unstable();
    let envelope = serde_json::json!({
        "token": token,
        "secretNames": names,
        "storages": bindings.storages,
        "databases": bindings.databases,
        "kv": bindings.kv,
    });
    envelope.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bindings<'a>(
        secrets: &'a HashMap<String, String>,
        storages: &'a HashMap<String, StorageBinding>,
        databases: &'a HashMap<String, DatabaseConnection>,
    ) -> Bindings<'a> {
        static NO_KV: std::sync::LazyLock<HashMap<String, KvConnection>> =
            std::sync::LazyLock::new(HashMap::new);
        Bindings {
            secrets,
            storages,
            databases,
            kv: &NO_KV,
        }
    }

    #[test]
    fn secrets_override_user_vars_without_copying_values_into_metadata() {
        let mut env = HashMap::from([("KEY".into(), "old".into())]);
        let secrets = HashMap::from([
            ("KEY".into(), "private\nmulti=line".into()),
            ("EMPTY".into(), String::new()),
        ]);
        apply(
            &mut env,
            "tok",
            bindings(&secrets, &HashMap::new(), &HashMap::new()),
        )
        .unwrap();
        assert_eq!(env["KEY"], "private\nmulti=line");
        assert_eq!(env["EMPTY"], "");
        let data = &env[TAKO_BOOTSTRAP_DATA_ENV];
        assert!(!data.contains("private"));
        let parsed: serde_json::Value = serde_json::from_str(data).unwrap();
        assert_eq!(parsed["secretNames"], serde_json::json!(["EMPTY", "KEY"]));
    }

    #[test]
    fn rejects_unsafe_environment_entries_without_echoing_values() {
        for key in [
            "TAKO_BOOTSTRAP_DATA",
            "TAKO_INTERNAL_SOCKET",
            "HOST",
            "PORT",
            "ENV",
            "LD_PRELOAD",
            "NODE_OPTIONS",
            "NEXT_PUBLIC_TOKEN",
            "VITE_KEY",
            "INVALID=KEY",
        ] {
            let err = validate_secret(key, "sensitive").unwrap_err();
            assert!(!err.contains("sensitive"));
        }
        assert!(validate_secret("KEY", "a\0b").is_err());
        assert!(validate_secret("KEY", &"x".repeat(128 * 1024)).is_err());
    }

    #[test]
    fn empty_secrets_preserve_sdk_bindings() {
        let secrets = HashMap::new();
        let databases = HashMap::from([(
            "main".to_string(),
            DatabaseConnection {
                url: "http://127.0.0.1:9845".to_string(),
                auth_token: "secret".to_string(),
            },
        )]);
        let bytes = envelope_string("T", bindings(&secrets, &HashMap::new(), &databases));
        let parsed: serde_json::Value = serde_json::from_str(&bytes).unwrap();
        let obj = parsed.as_object().expect("top level must be object");
        assert_eq!(
            obj.len(),
            5,
            "exactly token, secretNames, storages, databases, and kv keys"
        );
        assert!(parsed["kv"].as_object().unwrap().is_empty());
        assert!(obj.contains_key("token"));
        assert_eq!(obj["secretNames"], serde_json::json!([]));
        assert!(obj.contains_key("storages"));
        assert_eq!(parsed["databases"]["main"]["authToken"], "secret");
    }
}
