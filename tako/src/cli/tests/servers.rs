use super::*;

#[test]
fn server_pairing_uses_a_protected_prompt_or_explicit_stdin() {
    for from_stdin in [false, true] {
        let mut args = vec![
            "tako",
            "network",
            "server",
            "add",
            "--network",
            "production",
            "--name",
            "edge",
        ];
        if from_stdin {
            args.push("--token-stdin");
        }
        let cli = Cli::try_parse_from(args).unwrap();
        let Some(Commands::Network(commands::network::NetworkCommands::Server(
            server::ServerCommands::Add {
                name, token_stdin, ..
            },
        ))) = cli.command
        else {
            panic!("expected server add")
        };
        assert_eq!(name.unwrap().as_str(), "edge");
        assert_eq!(cli.network_flag.as_deref(), Some("production"));
        assert_eq!(token_stdin, from_stdin);
    }
    for unexpected in [
        "example.com",
        "admin@example.com",
        "placeholder-token",
        "--vpn",
        "--ssh-key",
    ] {
        assert!(Cli::try_parse_from(["tako", "network", "server", "add", unexpected]).is_err());
    }
}

#[test]
fn host_maintenance_accepts_explicit_ssh_settings() {
    for operation in ["reload", "upgrade", "remove"] {
        assert!(
            Cli::try_parse_from([
                "tako",
                "network",
                "server",
                operation,
                "edge",
                "--ssh-host",
                "edge.internal",
                "--ssh-port",
                "2222",
                "--ssh-key",
                "/keys/maintenance"
            ])
            .is_ok()
        );
    }
}

#[test]
fn servers_remove_parses() {
    let cli = Cli::try_parse_from(["tako", "network", "server", "remove", "prod"]).unwrap();
    let Commands::Network(commands::network::NetworkCommands::Server(
        server::ServerCommands::Remove {
            name,
            uninstall,
            yes,
            ..
        },
    )) = cli.command.expect("command")
    else {
        panic!("expected Servers::Remove");
    };
    assert_eq!(name.as_deref(), Some("prod"));
    assert!(!uninstall && !yes);

    let cli = Cli::try_parse_from([
        "tako",
        "network",
        "server",
        "rm",
        "prod",
        "--uninstall",
        "-y",
    ])
    .unwrap();
    let Commands::Network(commands::network::NetworkCommands::Server(
        server::ServerCommands::Remove {
            name,
            uninstall,
            yes,
            ..
        },
    )) = cli.command.expect("command")
    else {
        panic!("expected Servers::Remove");
    };
    assert_eq!(name.as_deref(), Some("prod"));
    assert!(uninstall && yes);
}

#[test]
fn servers_remove_without_name_parses_for_selector() {
    let cli = Cli::try_parse_from(["tako", "network", "server", "remove"]).unwrap();
    let Commands::Network(commands::network::NetworkCommands::Server(
        server::ServerCommands::Remove { name, .. },
    )) = cli.command.expect("command")
    else {
        panic!("expected Servers::Remove");
    };
    assert!(name.is_none());
}

#[test]
fn servers_revoke_is_membership_only_and_uninstall_is_gone() {
    let cli = Cli::try_parse_from(["tako", "network", "server", "revoke", "prod"]).unwrap();
    let Commands::Network(commands::network::NetworkCommands::Server(
        server::ServerCommands::Revoke { name, .. },
    )) = cli.command.expect("command")
    else {
        panic!("expected Servers::Revoke");
    };
    assert_eq!(name.as_deref(), Some("prod"));

    for args in [
        ["tako", "network", "server", "delete", "prod"],
        ["tako", "network", "server", "uninstall", "prod"],
    ] {
        assert!(Cli::try_parse_from(args).is_err(), "{args:?}");
    }
}

#[test]
fn servers_help_lists_remove_with_its_alias_and_revoke_without_any() {
    let mut cmd = Cli::command();
    let servers = cmd
        .find_subcommand_mut("network")
        .unwrap()
        .find_subcommand_mut("server")
        .unwrap();
    let mut help = Vec::new();
    servers.write_help(&mut help).unwrap();
    let help = String::from_utf8(help).unwrap();
    let line = |command: &str| {
        help.lines()
            .find(|line| line.trim_start().starts_with(&format!("{command} ")))
            .unwrap_or_else(|| panic!("expected {command} in help:\n{help}"))
            .to_string()
    };

    assert!(line("remove").contains("[alias: rm]"), "{}", line("remove"));
    assert!(!line("revoke").contains("alias"), "{}", line("revoke"));
}

#[test]
fn servers_list_parses() {
    let cli = Cli::try_parse_from(["tako", "network", "server", "list"]).unwrap();
    let Commands::Network(commands::network::NetworkCommands::Server(server::ServerCommands::List)) =
        cli.command.expect("command")
    else {
        panic!("expected Servers::List");
    };
}

#[test]
fn servers_ls_alias_parses() {
    let cli = Cli::try_parse_from(["tako", "network", "server", "ls"]).unwrap();
    let Commands::Network(commands::network::NetworkCommands::Server(server::ServerCommands::List)) =
        cli.command.expect("command")
    else {
        panic!("expected Servers::List");
    };
}

#[test]
fn servers_reload_parses_without_force() {
    let cli = Cli::try_parse_from(["tako", "network", "server", "reload", "prod"]).unwrap();
    let Commands::Network(commands::network::NetworkCommands::Server(
        server::ServerCommands::Reload { name, force, .. },
    )) = cli.command.expect("command")
    else {
        panic!("expected Servers::Reload");
    };
    assert_eq!(name, "prod");
    assert!(!force);
}

#[test]
fn servers_reload_parses_with_force() {
    let cli =
        Cli::try_parse_from(["tako", "network", "server", "reload", "prod", "--force"]).unwrap();
    let Commands::Network(commands::network::NetworkCommands::Server(
        server::ServerCommands::Reload { name, force, .. },
    )) = cli.command.expect("command")
    else {
        panic!("expected Servers::Reload");
    };
    assert_eq!(name, "prod");
    assert!(force);
}

#[test]
fn servers_upgrade_parses_without_name() {
    let cli = Cli::try_parse_from(["tako", "network", "server", "upgrade"]).unwrap();
    let Commands::Network(commands::network::NetworkCommands::Server(
        server::ServerCommands::Upgrade { name, .. },
    )) = cli.command.expect("command")
    else {
        panic!("expected Servers::Upgrade");
    };
    assert_eq!(name, None);
}

#[test]
fn servers_upgrade_parses_with_name() {
    let cli = Cli::try_parse_from(["tako", "network", "server", "upgrade", "prod"]).unwrap();
    let Commands::Network(commands::network::NetworkCommands::Server(
        server::ServerCommands::Upgrade { name, .. },
    )) = cli.command.expect("command")
    else {
        panic!("expected Servers::Upgrade");
    };
    assert_eq!(name, Some("prod".to_string()));
}

#[test]
fn every_command_accepts_a_network() {
    for args in [
        vec![
            "network",
            "server",
            "revoke",
            "edge",
            "--network",
            "staging",
        ],
        vec![
            "network",
            "server",
            "remove",
            "edge",
            "--network",
            "staging",
        ],
        vec![
            "network",
            "server",
            "reload",
            "edge",
            "--network",
            "staging",
        ],
        vec!["network", "server", "upgrade", "--network", "staging"],
        vec!["network", "client", "add", "ci", "--network", "staging"],
        vec!["--network", "staging", "deploy", "--env", "production"],
        vec![
            "secret",
            "set",
            "KEY",
            "--env",
            "production",
            "--network",
            "staging",
        ],
        vec!["ssh", "edge", "--network", "staging"],
        vec!["db", "list", "--network", "staging"],
    ] {
        let cli = Cli::try_parse_from(std::iter::once("tako").chain(args.iter().copied()))
            .unwrap_or_else(|error| panic!("{args:?}: {error}"));
        assert_eq!(cli.network_flag.as_deref(), Some("staging"), "{args:?}");
    }
}

#[test]
fn network_rename_parses_and_use_is_gone() {
    let cli = Cli::try_parse_from(["tako", "network", "rename", "work", "acme"]).unwrap();
    let Commands::Network(commands::network::NetworkCommands::Rename { network, alias }) =
        cli.command.expect("command")
    else {
        panic!("expected Network::Rename");
    };
    assert_eq!((network.as_str(), alias.as_str()), ("work", "acme"));
    assert!(Cli::try_parse_from(["tako", "network", "use", "staging"]).is_err());
}

#[test]
fn network_storage_uses_the_global_network_selector() {
    for command in ["show", "set"] {
        let mut args = vec![
            "tako",
            "network",
            "storage",
            command,
            "--network",
            "production",
        ];
        if command == "set" {
            args.extend([
                "--endpoint",
                "https://s3.example.com",
                "--bucket",
                "private",
                "--credentials-stdin",
            ]);
        }
        let cli = Cli::try_parse_from(args).unwrap();
        assert_eq!(cli.network_flag.as_deref(), Some("production"));
    }
}
