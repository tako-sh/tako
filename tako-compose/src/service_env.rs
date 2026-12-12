//! Values go to the runtime in the private RPC payload. They never appear in
//! the command, labels or a host process environment.
use std::collections::HashMap;
use tako_core::bootstrap::{
    CONTAINER_BOOTSTRAP_INLINE_LIMIT, CONTAINER_BOOTSTRAP_MARKER, CONTAINER_BOOTSTRAP_PATH,
    TAKO_BOOTSTRAP_DATA_ENV,
};

const SECRET_PREFIX: &str = "__TAKO_OCI_SECRET_";

#[derive(Default)]
pub(crate) struct ServiceEnv {
    pub(crate) values: Vec<(String, String)>,
}

impl ServiceEnv {
    pub(crate) fn insert(
        &mut self,
        args: &mut Vec<String>,
        key: &str,
        value: &str,
        sdk: bool,
    ) -> Result<(), String> {
        if key.is_empty()
            || key.starts_with(|c: char| c.is_ascii_digit())
            || key.starts_with(SECRET_PREFIX)
            || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || value.contains('\0')
        {
            return Err("Invalid or reserved application environment variable".into());
        }
        let value = if sdk
            && key == TAKO_BOOTSTRAP_DATA_ENV
            && value.len() > CONTAINER_BOOTSTRAP_INLINE_LIMIT
        {
            self.secret(
                args,
                value,
                &format!("type=mount,target={CONTAINER_BOOTSTRAP_PATH},mode=0444"),
            );
            CONTAINER_BOOTSTRAP_MARKER
        } else {
            value
        };
        if key.len() + value.len() + 2 > 128 * 1024 {
            return Err(format!(
                "Variable '{key}' exceeds the Linux environment limit. Use an SDK secret instead."
            ));
        }
        self.values.push((key.into(), value.into()));
        Ok(())
    }

    pub(crate) fn secret(&mut self, args: &mut Vec<String>, value: &str, flags: &str) {
        // References are local to this create request. No global secrets
        // survive a failed rollout or collide with another generation.
        let name = format!("resource{}", self.values.len());
        args.push(format!("--secret={name},{flags}"));
        self.values
            .push((format!("{SECRET_PREFIX}{name}"), value.to_owned()));
    }
}

/// Prepare a standalone HTTP, hook or worker environment using the same file
/// transport as a Compose SDK service for envelopes above the inline limit.
pub fn prepare(
    args: &mut Vec<String>,
    env: &HashMap<String, String>,
) -> Result<Vec<(String, String)>, String> {
    let delimiter = args
        .iter()
        .position(|a| a == "--")
        .ok_or("Missing runtime image")?;
    let mut flags = Vec::new();
    let mut values = ServiceEnv::default();
    for (key, value) in env {
        values.insert(&mut flags, key, value, true)?;
    }
    args.splice(delimiter..delimiter, flags);
    Ok(values.values)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserve_multiline_values_and_mount_large_sdk_bootstraps() {
        let payload = "sensitive".repeat(60000);
        let env = HashMap::from([
            (TAKO_BOOTSTRAP_DATA_ENV.into(), payload.clone()),
            ("CERT".into(), "secret\nvalue".into()),
        ]);
        let mut args = vec!["--".into(), "image".into(), "--".into()];
        let values = prepare(&mut args, &env).unwrap();
        assert!(args[0].starts_with("--secret="));
        assert!(!args.join("").contains("sensitive"));
        assert_eq!(args[1], "--");
        assert!(values.contains(&("CERT".into(), "secret\nvalue".into())));
        assert!(values.contains(&(
            TAKO_BOOTSTRAP_DATA_ENV.into(),
            CONTAINER_BOOTSTRAP_MARKER.into()
        )));
        assert!(
            values
                .iter()
                .any(|(key, value)| key.starts_with(SECRET_PREFIX) && value == &payload)
        );
    }

    #[test]
    fn reject_reserved_keys_and_invalid_environment() {
        for (key, value) in [
            ("__TAKO_OCI_SECRET_resource0", "v"),
            ("1key", "v"),
            ("KEY", "invalid\0"),
            ("KEY", &"s".repeat(131072)),
        ] {
            let mut args = vec!["--".into(), "image".into()];
            assert!(prepare(&mut args, &HashMap::from([(key.into(), value.into())])).is_err());
            assert_eq!(args.len(), 2);
        }
    }
}
