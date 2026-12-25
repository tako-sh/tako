//! Values go to the runtime in the private RPC payload. They never appear in
//! the command, labels or a host process environment.
use std::collections::HashMap;
use tako_core::bootstrap::{
    CONTAINER_BOOTSTRAP_INLINE_LIMIT, CONTAINER_BOOTSTRAP_MARKER, CONTAINER_BOOTSTRAP_PATH,
    TAKO_BOOTSTRAP_DATA_ENV,
};

use tako_oci::service::{Secret, Service};

pub(crate) fn insert(
    service: &mut Service,
    key: &str,
    value: &str,
    sdk: bool,
) -> Result<(), String> {
    if key.is_empty()
        || key.starts_with(|c: char| c.is_ascii_digit())
        || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || value.contains('\0')
    {
        return Err("Invalid application environment variable".into());
    }
    let value = if sdk
        && key == TAKO_BOOTSTRAP_DATA_ENV
        && value.len() > CONTAINER_BOOTSTRAP_INLINE_LIMIT
    {
        service.secrets.push(Secret {
            target: CONTAINER_BOOTSTRAP_PATH.into(),
            value: value.into(),
            mode: 0o444,
            uid: 0,
            gid: 0,
        });
        CONTAINER_BOOTSTRAP_MARKER
    } else {
        value
    };
    if key.len() + value.len() + 2 > 128 * 1024 {
        return Err(format!(
            "Variable '{key}' exceeds the Linux environment limit. Use a mounted file for larger values."
        ));
    }
    service.env.push((key.into(), value.into()));
    Ok(())
}

/// Prepare a standalone HTTP, hook or worker environment using the same file
/// transport as a Compose SDK service for envelopes above the inline limit.
pub fn prepare(service: &mut Service, env: &HashMap<String, String>) -> Result<(), String> {
    for (key, value) in env {
        insert(service, key, value, true)?;
    }
    Ok(())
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
        let mut service = Service::default();
        prepare(&mut service, &env).unwrap();
        assert!(!format!("{service:?}").contains("sensitive"));
        assert!(
            service
                .env
                .contains(&("CERT".into(), "secret\nvalue".into()))
        );
        assert!(service.env.contains(&(
            TAKO_BOOTSTRAP_DATA_ENV.into(),
            CONTAINER_BOOTSTRAP_MARKER.into()
        )));
        assert_eq!(service.secrets[0].value, payload);
        assert_eq!(service.secrets[0].target, CONTAINER_BOOTSTRAP_PATH);
    }

    #[test]
    fn reject_invalid_environment() {
        for (key, value) in [
            ("1key", "v"),
            ("KEY", "invalid\0"),
            ("KEY", &"s".repeat(131072)),
        ] {
            let mut service = Service::default();
            assert!(insert(&mut service, key, value, true).is_err());
            assert!(service.env.is_empty());
        }
    }
}
