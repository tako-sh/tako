use super::*;

#[test]
fn secrets_key_export_parses_with_env() {
    let cli =
        Cli::try_parse_from(["tako", "secret", "key", "export", "--env", "production"]).unwrap();

    let Some(Commands::Secret(secret::SecretCommands::Key(SecretKeyCommands::Export { env }))) =
        cli.command
    else {
        panic!("expected Secrets::Key::Export");
    };

    assert_eq!(env.as_deref(), Some("production"));
}

#[test]
fn secrets_key_import_parses() {
    let cli = Cli::try_parse_from(["tako", "secret", "key", "import"]).unwrap();

    let Some(Commands::Secret(secret::SecretCommands::Key(SecretKeyCommands::Import {
        passphrase,
        env,
    }))) = cli.command
    else {
        panic!("expected Secrets::Key::Import");
    };

    assert!(!passphrase);
    assert_eq!(env, None);
}

#[test]
fn secrets_key_import_parses_with_env() {
    let cli =
        Cli::try_parse_from(["tako", "secret", "key", "import", "--env", "production"]).unwrap();

    let Some(Commands::Secret(secret::SecretCommands::Key(SecretKeyCommands::Import {
        passphrase,
        env,
    }))) = cli.command
    else {
        panic!("expected Secrets::Key::Import");
    };

    assert!(!passphrase);
    assert_eq!(env.as_deref(), Some("production"));
}

#[test]
fn secrets_key_import_passphrase_parses_with_env() {
    let cli = Cli::try_parse_from([
        "tako",
        "secret",
        "key",
        "import",
        "--passphrase",
        "--env",
        "production",
    ])
    .unwrap();

    let Some(Commands::Secret(secret::SecretCommands::Key(SecretKeyCommands::Import {
        passphrase,
        env,
    }))) = cli.command
    else {
        panic!("expected Secrets::Key::Import");
    };

    assert!(passphrase);
    assert_eq!(env.as_deref(), Some("production"));
}

#[test]
fn secrets_set_parses_expiry() {
    let cli = Cli::try_parse_from([
        "tako",
        "secret",
        "set",
        "API_KEY",
        "--env",
        "production",
        "--expires-on",
        "2099-01-01",
    ])
    .unwrap();

    let Some(Commands::Secret(secret::SecretCommands::Set {
        name,
        env,
        expires_on,
        ..
    })) = cli.command
    else {
        panic!("expected Secrets::Set");
    };

    assert_eq!(name, "API_KEY");
    assert_eq!(env.as_deref(), Some("production"));
    assert_eq!(expires_on.as_deref(), Some("2099-01-01"));
}

#[test]
fn secrets_remove_aliases_parse() {
    let cli = Cli::try_parse_from(["tako", "secret", "remove", "API_KEY"]).unwrap();
    let Some(Commands::Secret(secret::SecretCommands::Rm { name, env, .. })) = cli.command else {
        panic!("expected Secrets::Rm");
    };
    assert_eq!(name, "API_KEY");
    assert!(env.is_none());

    let cli = Cli::try_parse_from(["tako", "secret", "delete", "API_KEY"]).unwrap();
    let Some(Commands::Secret(secret::SecretCommands::Rm { name, env, .. })) = cli.command else {
        panic!("expected Secrets::Rm");
    };
    assert_eq!(name, "API_KEY");
    assert!(env.is_none());
}

#[test]
fn secrets_list_parses() {
    let cli = Cli::try_parse_from(["tako", "secret", "list"]).unwrap();
    let Some(Commands::Secret(secret::SecretCommands::List)) = cli.command else {
        panic!("expected Secrets::List");
    };
}

#[test]
fn workspace_secret_flags() {
    for op in ["set", "bind", "unbind", "rm"] {
        assert!(
            Cli::try_parse_from(["tako", "secret", op, "api_key", "--env", "production"]).is_ok()
        );
        for invalid in ["two words", "my-key", "2fa"] {
            assert!(Cli::try_parse_from(["tako", "secret", op, invalid]).is_err());
        }
    }
    assert!(Cli::try_parse_from(["tako", "secret", "set", "token", "--no-bind"]).is_ok());
    assert!(
        Cli::try_parse_from([
            "tako",
            "secret",
            "set",
            "token",
            "--no-bind",
            "--service",
            "api"
        ])
        .is_err()
    );
    for op in ["bind", "unbind"] {
        assert!(
            Cli::try_parse_from([
                "tako",
                "secret",
                op,
                "token",
                "--project",
                "shop",
                "--service",
                "api"
            ])
            .is_ok()
        );
    }
}
