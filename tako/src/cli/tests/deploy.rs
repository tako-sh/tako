use super::*;

#[test]
fn deploy_without_env_parses_env_as_none() {
    let cli = Cli::try_parse_from(["tako", "deploy"]).unwrap();
    let Some(Commands::Deploy { env, yes, .. }) = cli.command else {
        panic!("expected Deploy");
    };
    assert!(env.is_none());
    assert!(!yes);
}

#[test]
fn deploy_with_env_parses_env_value() {
    let cli = Cli::try_parse_from(["tako", "deploy", "--env", "staging"]).unwrap();
    let Some(Commands::Deploy { env, .. }) = cli.command else {
        panic!("expected Deploy");
    };
    assert_eq!(env.as_deref(), Some("staging"));
}

#[test]
fn scale_parses_instances_and_env() {
    let cli = Cli::try_parse_from(["tako", "scale", "3", "--env", "staging"]).unwrap();
    let Some(Commands::Scale {
        instances,
        env,
        server,
        app,
        ..
    }) = cli.command
    else {
        panic!("expected Scale");
    };
    assert_eq!(instances, Some(3));
    assert_eq!(env.as_deref(), Some("staging"));
    assert!(server.is_none());
    assert!(app.is_none());
}

#[test]
fn scale_parses_server_env_and_app() {
    let cli = Cli::try_parse_from([
        "tako",
        "scale",
        "2",
        "--server",
        "la-1",
        "--env",
        "production",
        "--app",
        "my-app",
    ])
    .unwrap();
    let Some(Commands::Scale {
        instances,
        env,
        server,
        app,
        ..
    }) = cli.command
    else {
        panic!("expected Scale");
    };
    assert_eq!(instances, Some(2));
    assert_eq!(env.as_deref(), Some("production"));
    assert_eq!(server.as_deref(), Some("la-1"));
    assert_eq!(app.as_deref(), Some("my-app"));
}

#[test]
fn deploy_parses_yes_flag() {
    let cli = Cli::try_parse_from(["tako", "deploy", "--yes"]).unwrap();
    let Some(Commands::Deploy { yes, .. }) = cli.command else {
        panic!("expected Deploy");
    };
    assert!(yes);
}

#[test]
fn deploy_parses_yes_short_flag() {
    let cli = Cli::try_parse_from(["tako", "deploy", "-y"]).unwrap();
    let Some(Commands::Deploy { yes, .. }) = cli.command else {
        panic!("expected Deploy");
    };
    assert!(yes);
}

#[test]
fn deploy_parses_force_flag_separately_from_yes() {
    let cli = Cli::try_parse_from(["tako", "deploy", "--force"]).unwrap();
    let Some(Commands::Deploy { force, yes, .. }) = cli.command else {
        panic!("expected Deploy");
    };
    assert!(force);
    assert!(!yes);
}

#[test]
fn releases_list_parses() {
    let cli = Cli::try_parse_from(["tako", "release", "list"]).unwrap();
    let Some(Commands::Release(releases::ReleaseCommands::List { env })) = cli.command else {
        panic!("expected Releases::List");
    };
    assert!(env.is_none());
}

#[test]
fn releases_list_parses_with_env() {
    let cli = Cli::try_parse_from(["tako", "release", "list", "--env", "staging"]).unwrap();
    let Some(Commands::Release(releases::ReleaseCommands::List { env })) = cli.command else {
        panic!("expected Releases::List");
    };
    assert_eq!(env.as_deref(), Some("staging"));
}

#[test]
fn releases_ls_alias_parses() {
    let cli = Cli::try_parse_from(["tako", "release", "ls"]).unwrap();
    let Some(Commands::Release(releases::ReleaseCommands::List { env })) = cli.command else {
        panic!("expected Releases::List");
    };
    assert!(env.is_none());
}

#[test]
fn releases_rollback_parses_release_id_and_yes_flag() {
    let cli = Cli::try_parse_from(["tako", "release", "rollback", "abc1234", "--yes"]).unwrap();
    let Some(Commands::Release(releases::ReleaseCommands::Rollback { release, env, yes })) =
        cli.command
    else {
        panic!("expected Releases::Rollback");
    };
    assert_eq!(release, "abc1234");
    assert!(env.is_none());
    assert!(yes);
}

#[test]
fn delete_without_env_parses_env_as_none() {
    let cli = Cli::try_parse_from(["tako", "delete"]).unwrap();
    let Some(Commands::Delete {
        env, server, yes, ..
    }) = cli.command
    else {
        panic!("expected Delete");
    };
    assert!(env.is_none());
    assert!(server.is_none());
    assert!(!yes);
}

#[test]
fn lifecycle_commands_select_individual_compose_apps() {
    for verb in ["start", "stop"] {
        let cli = Cli::try_parse_from([
            "tako",
            verb,
            "--service",
            "api",
            "--env",
            "production",
            "--server",
            "prod",
            "--app",
            "shop",
        ])
        .unwrap();
        let (service, env, server, app) = match cli.command.unwrap() {
            Commands::Start {
                service,
                env,
                server,
                app,
            }
            | Commands::Stop {
                service,
                env,
                server,
                app,
            } => (service, env, server, app),
            _ => panic!("expected lifecycle command"),
        };
        assert_eq!(service.as_deref(), Some("api"));
        assert_eq!(env.as_deref(), Some("production"));
        assert_eq!(server.as_deref(), Some("prod"));
        assert_eq!(app.as_deref(), Some("shop"));
    }
}

#[test]
fn delete_aliases_parse() {
    let cli = Cli::try_parse_from(["tako", "rm", "--env", "staging"]).unwrap();
    let Some(Commands::Delete { env, .. }) = cli.command else {
        panic!("expected Delete");
    };
    assert_eq!(env.as_deref(), Some("staging"));

    let cli = Cli::try_parse_from(["tako", "remove", "--env", "staging"]).unwrap();
    let Some(Commands::Delete { env, .. }) = cli.command else {
        panic!("expected Delete");
    };
    assert_eq!(env.as_deref(), Some("staging"));
}

#[test]
fn delete_parses_server_flag() {
    let cli = Cli::try_parse_from(["tako", "delete", "--server", "lax"]).unwrap();
    let Some(Commands::Delete {
        env, server, yes, ..
    }) = cli.command
    else {
        panic!("expected Delete");
    };
    assert!(env.is_none());
    assert_eq!(server.as_deref(), Some("lax"));
    assert!(!yes);
}

#[test]
fn delete_parses_env_and_server_flags_together() {
    let cli =
        Cli::try_parse_from(["tako", "delete", "--env", "production", "--server", "lax"]).unwrap();
    let Some(Commands::Delete {
        env, server, yes, ..
    }) = cli.command
    else {
        panic!("expected Delete");
    };
    assert_eq!(env.as_deref(), Some("production"));
    assert_eq!(server.as_deref(), Some("lax"));
    assert!(!yes);
}

#[test]
fn upgrade_command_parses() {
    let cli = Cli::try_parse_from(["tako", "upgrade"]).unwrap();
    assert!(matches!(cli.command, Some(Commands::Upgrade)));
}

#[test]
fn deploy_parses_and_trims_release_description() {
    let cli = Cli::try_parse_from([
        "tako",
        "deploy",
        "--description",
        "  Fix reconnect handling  ",
    ])
    .unwrap();
    let Some(Commands::Deploy { description, .. }) = cli.command else {
        panic!("expected Deploy");
    };
    assert_eq!(description.as_deref(), Some("Fix reconnect handling"));
}

#[test]
fn deploy_rejects_blank_release_description() {
    assert!(Cli::try_parse_from(["tako", "deploy", "--description", "  "]).is_err());
}

#[test]
fn scale_compose_service_and_reset_arguments() {
    let cli = Cli::try_parse_from(["tako", "scale", "5", "--service", "api"]).unwrap();
    assert!(
        matches!(cli.command, Some(Commands::Scale { instances: Some(5), service: Some(s), reset: false, .. }) if s == "api")
    );
    let cli = Cli::try_parse_from(["tako", "scale", "--reset", "--service", "worker"]).unwrap();
    assert!(
        matches!(cli.command, Some(Commands::Scale { instances: None, service: Some(s), reset: true, .. }) if s == "worker")
    );
    assert!(Cli::try_parse_from(["tako", "scale"]).is_err());
    assert!(Cli::try_parse_from(["tako", "scale", "5", "--reset"]).is_err());
}

#[test]
fn deploy_promotes_only_digest_pinned_images() {
    let image = format!("ghcr.io/team/project@sha256:{}", "a".repeat(64));
    let web = format!("web={image}");
    let worker = format!("worker={image}");
    assert!(Cli::try_parse_from(["tako", "deploy", "--image", &image]).is_ok());
    assert!(Cli::try_parse_from(["tako", "deploy", "--image", "app:latest"]).is_err());
    assert!(
        Cli::try_parse_from([
            "tako",
            "deploy",
            "--service-image",
            &web,
            "--service-image",
            &worker
        ])
        .is_ok()
    );
    assert!(
        Cli::try_parse_from(["tako", "deploy", "--service-image", &web, "--image", &image])
            .is_err()
    );
}
