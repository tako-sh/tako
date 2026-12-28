use super::*;
use crate::config::{EnvConfig, ServerEntry, ServerInventory, TakoToml};
use tempfile::TempDir;

#[test]
fn release_snapshot_rechecks_expiry_after_a_valid_preflight_snapshot() {
    let mut config = TakoToml::default();
    config
        .envs
        .insert("production".into(), EnvConfig::default());
    let mut secrets = SecretsStore::default();
    secrets.ensure_env_key_id("production").unwrap();
    secrets
        .set("production", "API_KEY", "encrypted".into())
        .unwrap();
    let initial =
        validate_release_secret_snapshot(&config, &secrets, "demo", "production", 1, true);
    assert!(
        !initial.has_errors(),
        "The initial snapshot should be valid"
    );

    // The final network sync can observe a concurrent change after preflight.
    secrets
        .environments
        .get_mut("production")
        .unwrap()
        .app
        .get_mut("API_KEY")
        .unwrap()
        .expires_on = Some("2000-01-01".into());
    for configure in [false, true] {
        let result =
            validate_release_secret_snapshot(&config, &secrets, "demo", "production", 1, configure);
        assert!(
            result
                .errors
                .iter()
                .any(|error| error.contains("API_KEY") && error.contains("expired on 2000-01-01")),
            "The final snapshot must reject an expired app secret"
        );
    }
}

#[test]
fn release_snapshot_rechecks_removed_credentials_only_for_binding_administrators() {
    let mut config = TakoToml::default();
    config.envs.insert(
        "production".into(),
        EnvConfig {
            route: Some("*.example.com".into()),
            ..Default::default()
        },
    );
    let mut secrets = SecretsStore::default();
    secrets.ensure_env_key_id("production").unwrap();
    secrets
        .set_credential(
            "production",
            crate::config::SSL_CLOUDFLARE_CREDENTIAL_NAME,
            crate::config::EncryptedSecretValue::new("encrypted".into(), None),
        )
        .unwrap();
    let initial =
        validate_release_secret_snapshot(&config, &secrets, "demo", "production", 1, true);
    assert!(
        !initial.has_errors(),
        "The initial snapshot should be valid"
    );
    secrets
        .remove_credential("production", crate::config::SSL_CLOUDFLARE_CREDENTIAL_NAME)
        .unwrap();
    let result = validate_release_secret_snapshot(&config, &secrets, "demo", "production", 1, true);
    assert!(
        result
            .errors
            .iter()
            .any(|error| error.contains("ssl.cloudflare")),
        "The final snapshot must reject a removed SSL credential"
    );
    // Scoped deployment clients reuse the server's provisioned credentials.
    assert!(
        !validate_release_secret_snapshot(&config, &secrets, "demo", "production", 1, false,)
            .has_errors()
    );
}

#[test]
fn resolve_deploy_environment_prefers_explicit_env() {
    let mut config = TakoToml::default();
    config.envs.insert(
        "production".to_string(),
        EnvConfig {
            route: Some("prod.example.com".to_string()),
            ..Default::default()
        },
    );
    config.envs.insert(
        "staging".to_string(),
        EnvConfig {
            route: Some("staging.example.com".to_string()),
            ..Default::default()
        },
    );

    let resolved = resolve_deploy_environment(Some("staging"), &config).unwrap();
    assert_eq!(resolved, "staging");
}

#[test]
fn resolve_build_preset_ref_prefers_tako_toml_override() {
    let temp = TempDir::new().unwrap();
    let config = TakoToml {
        runtime: Some("bun".to_string()),
        preset: Some("tanstack-start@abc1234".to_string()),
        ..Default::default()
    };

    assert_eq!(
        resolve_build_preset_ref(temp.path(), &config).unwrap(),
        "javascript/tanstack-start@abc1234"
    );
}

#[test]
fn resolve_build_preset_ref_qualifies_runtime_local_alias() {
    let temp = TempDir::new().unwrap();
    let config = TakoToml {
        runtime: Some("bun".to_string()),
        preset: Some("tanstack-start".to_string()),
        ..Default::default()
    };

    assert_eq!(
        resolve_build_preset_ref(temp.path(), &config).unwrap(),
        "javascript/tanstack-start"
    );
}

#[test]
fn resolve_build_preset_ref_errors_when_runtime_is_unknown_for_local_alias() {
    let temp = TempDir::new().unwrap();
    let config = TakoToml {
        preset: Some("tanstack-start".to_string()),
        ..Default::default()
    };

    let err = resolve_build_preset_ref(temp.path(), &config).unwrap_err();
    assert!(err.contains("Cannot resolve preset"));
}

#[test]
fn package_json_defaults_to_node_unless_bun_is_detected() {
    let temp = TempDir::new().unwrap();
    std::fs::write(temp.path().join("package.json"), r#"{"name":"demo"}"#).unwrap();
    let config = TakoToml::default();
    let preset = resolve_build_preset_ref(temp.path(), &config).unwrap();
    assert_eq!(
        resolve_effective_build_adapter(temp.path(), &config, &preset).unwrap(),
        BuildAdapter::Node
    );
    std::fs::write(temp.path().join("bun.lock"), "").unwrap();
    assert_eq!(
        resolve_build_preset_ref(temp.path(), &config).unwrap(),
        "bun"
    );
}

#[test]
fn resolve_build_preset_ref_uses_build_adapter_override_when_preset_is_missing() {
    let temp = TempDir::new().unwrap();
    std::fs::write(temp.path().join("package.json"), r#"{"name":"demo"}"#).unwrap();
    let config = TakoToml {
        runtime: Some("bun".to_string()),
        ..Default::default()
    };
    assert_eq!(
        resolve_build_preset_ref(temp.path(), &config).unwrap(),
        "bun"
    );
}

#[test]
fn node_supports_generated_images_and_the_nextjs_preset() {
    let temp = TempDir::new().unwrap();
    let config = TakoToml {
        runtime: Some("node".to_string()),
        ..Default::default()
    };
    assert_eq!(
        resolve_build_preset_ref(temp.path(), &config).unwrap(),
        "node"
    );
    std::fs::write(temp.path().join("bun.lock"), "").unwrap();
    let next = TakoToml::parse("preset='nextjs@abc1234'").unwrap();
    let preset = resolve_build_preset_ref(temp.path(), &next).unwrap();
    assert_eq!(preset, "javascript/nextjs@abc1234");
    assert_eq!(
        resolve_effective_build_adapter(temp.path(), &next, &preset).unwrap(),
        BuildAdapter::Node
    );
}

#[test]
fn compiled_requires_bun_after_runtime_detection() {
    let temp = TempDir::new().unwrap();
    std::fs::write(temp.path().join("package.json"), "{}").unwrap();
    let config = TakoToml::parse("compile=true").unwrap();
    let preset = resolve_build_preset_ref(temp.path(), &config).unwrap();
    assert!(
        resolve_effective_build_adapter(temp.path(), &config, &preset)
            .unwrap_err()
            .contains("Bun")
    );
}

#[test]
fn resolve_build_preset_ref_rejects_unknown_build_adapter_override() {
    let temp = TempDir::new().unwrap();
    let config = TakoToml {
        runtime: Some("python".to_string()),
        ..Default::default()
    };
    let err = resolve_build_preset_ref(temp.path(), &config).unwrap_err();
    assert!(err.contains("Invalid runtime"));
}

#[test]
fn resolve_effective_build_adapter_uses_preset_group_when_detection_is_unknown() {
    let temp = TempDir::new().unwrap();
    let config = TakoToml::default();

    let adapter = resolve_effective_build_adapter(temp.path(), &config, "bun").unwrap();
    assert_eq!(adapter, BuildAdapter::Bun);
}

#[test]
fn resolve_effective_build_adapter_prefers_runtime_override() {
    let temp = TempDir::new().unwrap();
    let config = TakoToml {
        runtime: Some("bun".to_string()),
        ..Default::default()
    };

    let adapter = resolve_effective_build_adapter(temp.path(), &config, "go").unwrap();
    assert_eq!(adapter, BuildAdapter::Bun);
}

#[test]
fn explicit_start_ignores_frontend_tooling_and_ancestor_bun_lock() {
    let temp = TempDir::new().unwrap();
    let project = temp.path().join("apps/native");
    let workflows = project.join("src/workflows");
    std::fs::create_dir_all(&workflows).unwrap();
    std::fs::write(project.join("package.json"), r#"{"name":"asset-tooling"}"#).unwrap();
    std::fs::write(workflows.join("frontend.ts"), "export default {};").unwrap();
    let mut config = TakoToml {
        start: vec!["bin/app".into(), "--serve".into()],
        ..Default::default()
    };

    let adapter = |config: &TakoToml| {
        let preset = resolve_build_preset_ref(&project, config).unwrap();
        resolve_effective_build_adapter(&project, config, &preset).unwrap()
    };

    assert_eq!(adapter(&config), BuildAdapter::Unknown);
    std::fs::write(temp.path().join("bun.lock"), "").unwrap();
    assert_eq!(adapter(&config), BuildAdapter::Unknown);
    assert!(!project_needs_workflows(&project, &config));

    config.workflows.base.run = Some(vec!["bin/worker".into()]);
    assert!(project_needs_workflows(&project, &config));
}

#[test]
fn explicit_start_preserves_a_configured_runtime_or_preset() {
    let temp = TempDir::new().unwrap();
    std::fs::write(
        temp.path().join("package.json"),
        r#"{"name":"asset-tooling"}"#,
    )
    .unwrap();
    let mut config = TakoToml {
        start: vec!["bin/app".into()],
        preset: Some("bun".into()),
        ..Default::default()
    };
    let adapter = |config: &TakoToml| {
        let preset = resolve_build_preset_ref(temp.path(), config).unwrap();
        resolve_effective_build_adapter(temp.path(), config, &preset).unwrap()
    };

    assert_eq!(adapter(&config), BuildAdapter::Bun);
    config.runtime = Some("go".into());
    config.preset = None;
    assert_eq!(adapter(&config), BuildAdapter::Go);
}

#[test]
fn resolve_deploy_environment_rejects_development() {
    let config = TakoToml::default();

    let err = resolve_deploy_environment(Some("development"), &config).unwrap_err();
    assert!(err.contains("reserved for local development"));
}

#[test]
fn resolve_deploy_environment_defaults_to_production_with_single_server() {
    let mut config = TakoToml::default();
    config.envs.insert(
        "production".to_string(),
        EnvConfig {
            route: Some("prod.example.com".to_string()),
            ..Default::default()
        },
    );

    let resolved = resolve_deploy_environment(None, &config).unwrap();
    assert_eq!(resolved, "production");
}

#[test]
fn resolve_deploy_environment_defaults_to_production() {
    let mut config = TakoToml::default();
    config.envs.insert(
        "production".to_string(),
        EnvConfig {
            route: Some("prod.example.com".to_string()),
            ..Default::default()
        },
    );

    let resolved = resolve_deploy_environment(None, &config).unwrap();
    assert_eq!(resolved, "production");
}

#[test]
fn resolve_deploy_environment_rejects_missing_requested_environment() {
    let mut config = TakoToml::default();
    config.envs.insert(
        "production".to_string(),
        EnvConfig {
            route: Some("prod.example.com".to_string()),
            ..Default::default()
        },
    );

    let err = resolve_deploy_environment(Some("staging"), &config).unwrap_err();
    assert!(err.contains("Environment 'staging' not found"));
}

#[test]
fn resolve_deploy_environment_rejects_missing_default_production_environment() {
    let mut config = TakoToml::default();
    config.envs.insert(
        "staging".to_string(),
        EnvConfig {
            route: Some("staging.example.com".to_string()),
            ..Default::default()
        },
    );

    let err = resolve_deploy_environment(None, &config).unwrap_err();
    assert!(err.contains("Environment 'production' not found"));
}

#[test]
fn should_confirm_production_deploy_requires_interactive_unless_skipped() {
    assert!(should_confirm_production_deploy("production", false, true));
    assert!(!should_confirm_production_deploy("production", true, true));
    assert!(!should_confirm_production_deploy(
        "production",
        false,
        false
    ));
    assert!(!should_confirm_production_deploy("staging", false, true));
}

#[test]
fn has_multiple_deploy_targets_is_false_for_single_production_env() {
    let mut config = TakoToml::default();
    config.envs.insert(
        "production".to_string(),
        EnvConfig {
            route: Some("prod.example.com".to_string()),
            ..Default::default()
        },
    );

    assert!(!has_multiple_deploy_targets(&config));
}

#[test]
fn has_multiple_deploy_targets_ignores_the_reserved_development_env() {
    let mut config = TakoToml::default();
    config.envs.insert(
        "production".to_string(),
        EnvConfig {
            route: Some("prod.example.com".to_string()),
            ..Default::default()
        },
    );
    config.envs.insert(
        "development".to_string(),
        EnvConfig {
            route: Some("localhost".to_string()),
            ..Default::default()
        },
    );

    assert!(!has_multiple_deploy_targets(&config));
}

#[test]
fn has_multiple_deploy_targets_is_true_with_staging_and_production() {
    let mut config = TakoToml::default();
    config.envs.insert(
        "production".to_string(),
        EnvConfig {
            route: Some("prod.example.com".to_string()),
            ..Default::default()
        },
    );
    config.envs.insert(
        "staging".to_string(),
        EnvConfig {
            route: Some("staging.example.com".to_string()),
            ..Default::default()
        },
    );

    assert!(has_multiple_deploy_targets(&config));
}

#[test]
fn format_production_deploy_confirm_prompt_is_short() {
    let prompt = format_production_deploy_confirm_prompt();
    assert!(prompt.contains("production"));
    assert!(!prompt.contains("--yes"));
}

#[test]
fn format_production_deploy_confirm_hint_mentions_yes_flag() {
    let hint = format_production_deploy_confirm_hint();
    assert!(hint.contains("--yes"));
    assert!(hint.contains("-y"));
}

#[test]
fn resolve_deploy_servers_prefers_explicit_mapping() {
    let mut config = TakoToml::default();
    config.envs.insert(
        "production".to_string(),
        EnvConfig {
            servers: vec!["prod-1".to_string()],
            ..Default::default()
        },
    );

    let mut servers = ServerInventory::default();
    servers.servers.insert(
        "prod-1".to_string(),
        ServerEntry {
            host: "127.0.0.1".to_string(),
            port: 22,
            description: None,
            ..Default::default()
        },
    );

    let resolved = resolve_deploy_server_names(&config, &servers, "production").unwrap();
    assert_eq!(resolved, vec!["prod-1".to_string()]);
}

#[test]
fn resolve_deploy_servers_require_explicit_mapping() {
    let mut config = TakoToml::default();
    config
        .envs
        .insert("production".to_string(), Default::default());

    let mut servers = ServerInventory::default();
    servers.servers.insert(
        "solo".to_string(),
        ServerEntry {
            host: "127.0.0.1".to_string(),
            port: 22,
            description: None,
            ..Default::default()
        },
    );

    let err = resolve_deploy_server_names(&config, &servers, "production").unwrap_err();
    assert!(err.contains("No servers configured for environment 'production'"));
}

#[test]
fn resolve_deploy_servers_errors_with_hint_when_no_global_servers_exist() {
    let mut config = TakoToml::default();
    config
        .envs
        .insert("production".to_string(), Default::default());
    let servers = ServerInventory::default();

    let err = resolve_deploy_server_names(&config, &servers, "production").unwrap_err();
    assert!(err.contains("No servers have been added"));
    assert!(err.contains("tako network server add"));
}

#[test]
fn resolve_deploy_servers_errors_for_non_production_without_mapping() {
    let mut config = TakoToml::default();
    config
        .envs
        .insert("staging".to_string(), Default::default());
    let mut servers = ServerInventory::default();
    servers.servers.insert(
        "solo".to_string(),
        ServerEntry {
            host: "127.0.0.1".to_string(),
            port: 22,
            description: None,
            ..Default::default()
        },
    );

    let err = resolve_deploy_server_names(&config, &servers, "staging").unwrap_err();
    assert!(err.contains("No servers configured for environment 'staging'"));
}

#[tokio::test]
async fn resolve_deploy_servers_with_setup_reports_the_error_without_a_network() {
    let config = TakoToml::default();
    let mut servers = ServerInventory::default();
    let err = resolve_deploy_server_names_with_setup(
        Default::default(),
        &config,
        &mut servers,
        "production",
    )
    .await
    .unwrap_err();
    assert!(err.contains("No servers"), "{err}");
}

#[test]
fn image_platform_accepts_oci_and_kernel_names() {
    for (arch, platform) in [
        ("x86_64", "linux/amd64"),
        ("amd64", "linux/amd64"),
        ("aarch64", "linux/arm64"),
        ("arm64", "linux/arm64"),
    ] {
        assert_eq!(image_platform(arch).unwrap(), platform);
    }
    assert!(image_platform("sparc").is_err());
}
