//! Invocation policy for each runnable clap path, including groups with a default action.
//! The CLI and MCP catalog share the same classification.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalPolicy {
    Default,
    /// The command owns interrupt handling and cleanup.
    Ignore,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StdioMode {
    Standard,
    /// MCP owns stdout for its protocol.
    Protocol,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InteractivePolicy {
    Allowed,
    Disabled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Effect {
    ReadOnly,
    NonDestructiveWrite,
    Destructive,
}

#[derive(Debug)]
pub struct CommandPolicy {
    pub path: &'static [&'static str],
    pub telemetry: &'static str,
    pub signal: SignalPolicy,
    pub stdio: StdioMode,
    pub interactive: InteractivePolicy,
    activate_identity: bool,
    effect: Effect,
    dry_run: bool,
    mcp: bool,
    generic_json: bool,
}

// Local commands may run project code. Never materialize TAKO_CLIENT_IDENTITY
// for them. The MCP subprocess resolves each tool's own policy.
const fn local(path: &'static [&'static str]) -> CommandPolicy {
    CommandPolicy {
        path,
        telemetry: path[0],
        signal: SignalPolicy::Default,
        stdio: StdioMode::Standard,
        interactive: InteractivePolicy::Allowed,
        activate_identity: false,
        effect: Effect::Destructive,
        dry_run: false,
        mcp: true,
        generic_json: false,
    }
}

const fn networked(path: &'static [&'static str]) -> CommandPolicy {
    CommandPolicy {
        activate_identity: true,
        ..local(path)
    }
}

impl CommandPolicy {
    const fn telemetry(mut self, name: &'static str) -> Self {
        self.telemetry = name;
        self
    }

    const fn dry_run(mut self) -> Self {
        self.dry_run = true;
        self
    }

    const fn read_only(mut self) -> Self {
        self.effect = Effect::ReadOnly;
        self
    }

    const fn non_destructive(mut self) -> Self {
        self.effect = Effect::NonDestructiveWrite;
        self
    }

    const fn exclude_from_mcp(mut self) -> Self {
        self.mcp = false;
        self
    }

    /// Only opt in for handlers that produce no structured output of their own.
    const fn generic_json(mut self) -> Self {
        self.generic_json = true;
        self
    }

    pub fn allows_dry_run(&self) -> bool {
        self.dry_run || self.is_read_only()
    }

    pub fn exposes_dry_run_argument(&self) -> bool {
        self.dry_run
    }

    pub fn activates_identity(&self) -> bool {
        self.activate_identity
    }

    pub fn emits_generic_json(&self) -> bool {
        self.generic_json
    }

    pub fn is_mcp_exposed(&self) -> bool {
        self.mcp
    }

    pub fn is_read_only(&self) -> bool {
        self.effect == Effect::ReadOnly
    }

    pub fn mcp_destructive(&self) -> bool {
        self.effect == Effect::Destructive
    }
}

static POLICIES: &[CommandPolicy] = &[
    local(&["init"]).exclude_from_mcp().generic_json(),
    local(&["agents"]).exclude_from_mcp().dry_run(),
    CommandPolicy {
        stdio: StdioMode::Protocol,
        interactive: InteractivePolicy::Disabled,
        ..local(&["mcp"]).exclude_from_mcp()
    },
    networked(&["logs"]).read_only(),
    local(&["dev"]),
    local(&["dev", "stop"]).telemetry("dev stop").generic_json(),
    local(&["dev", "list"]).telemetry("dev list").read_only(),
    networked(&["doctor"]).read_only(),
    networked(&["status"]).read_only(),
    local(&["run"]),
    CommandPolicy {
        interactive: InteractivePolicy::Disabled,
        ..local(&["version"]).read_only()
    },
    local(&["upgrade"]).exclude_from_mcp().generic_json(),
    local(&["completions"])
        .exclude_from_mcp()
        .dry_run()
        .generic_json(),
    CommandPolicy {
        signal: SignalPolicy::Ignore,
        ..local(&["preview"]).exclude_from_mcp()
    },
    local(&["generate"]).generic_json(),
    local(&["uninstall"]).exclude_from_mcp().generic_json(),
    local(&["auth", "login"]).exclude_from_mcp(),
    networked(&["auth", "enable"]).exclude_from_mcp().dry_run(),
    networked(&["auth", "disable"]).exclude_from_mcp().dry_run(),
    local(&["auth", "status"]).exclude_from_mcp().read_only(),
    local(&["auth", "logout"]).exclude_from_mcp(),
    networked(&["network", "sync"]).dry_run(),
    networked(&["network", "join"]).dry_run(),
    networked(&["network", "create"]).dry_run(),
    networked(&["network", "storage", "set"])
        .exclude_from_mcp()
        .dry_run(),
    networked(&["network", "storage", "show"])
        .dry_run()
        .read_only(),
    networked(&["network", "status"]).dry_run().read_only(),
    networked(&["network", "export"]).dry_run(),
    networked(&["network", "list"]).dry_run().read_only(),
    networked(&["network", "rename"])
        .dry_run()
        .non_destructive(),
    networked(&["network", "server", "drain"]).dry_run(),
    networked(&["network", "server", "resume"]).dry_run(),
    networked(&["network", "server", "add"]).dry_run(),
    networked(&["network", "server", "revoke"])
        .dry_run()
        .generic_json(),
    networked(&["network", "server", "remove"]).dry_run(),
    networked(&["network", "server", "list"])
        .dry_run()
        .read_only(),
    networked(&["network", "server", "reload"]).generic_json(),
    networked(&["network", "server", "upgrade"]).generic_json(),
    networked(&["network", "client", "add"]).dry_run(),
    networked(&["network", "client", "list"])
        .dry_run()
        .read_only(),
    networked(&["network", "client", "revoke"]).dry_run(),
    networked(&["connect"]).dry_run(),
    networked(&["disconnect"]).dry_run(),
    networked(&["ssh"]).dry_run(),
    networked(&["secret", "set"]).generic_json(),
    networked(&["secret", "bind"]).generic_json(),
    networked(&["secret", "unbind"]).generic_json(),
    networked(&["secret", "import"]).generic_json(),
    networked(&["secret", "rm"]).generic_json(),
    networked(&["secret", "list"]).read_only(),
    networked(&["secret", "sync"]).dry_run().generic_json(),
    networked(&["secret", "clear"]).dry_run(),
    networked(&["secret", "key", "export"]).generic_json(),
    networked(&["secret", "key", "import"]).generic_json(),
    networked(&["storage", "add"]).generic_json(),
    networked(&["storage", "credentials"]).generic_json(),
    networked(&["db", "create"]).dry_run(),
    networked(&["db", "list"]).read_only(),
    networked(&["db", "status"]).read_only(),
    networked(&["db", "query"]),
    networked(&["db", "migration", "new"]).dry_run(),
    networked(&["db", "migration", "list"]).read_only(),
    networked(&["db", "migration", "apply"]).dry_run(),
    networked(&["db", "backup"]).dry_run(),
    networked(&["db", "backups"]).read_only(),
    networked(&["db", "restore"]).dry_run(),
    networked(&["db", "import"]).dry_run(),
    networked(&["db", "export"]).dry_run(),
    networked(&["db", "reset"]).dry_run(),
    networked(&["db", "delete"]).dry_run(),
    networked(&["broker", "create"]).dry_run(),
    networked(&["broker", "status"]).read_only(),
    networked(&["kv", "create"]).dry_run(),
    networked(&["kv", "list"]).read_only(),
    networked(&["kv", "status"]).read_only(),
    networked(&["kv", "get"]).read_only(),
    networked(&["kv", "put"]),
    networked(&["kv", "delete-key"]),
    networked(&["kv", "backup"]).dry_run(),
    networked(&["kv", "backups"]).read_only(),
    networked(&["kv", "restore"]).dry_run(),
    networked(&["kv", "import"]).dry_run(),
    networked(&["kv", "export"]).dry_run(),
    networked(&["kv", "delete"]).dry_run(),
    networked(&["credential"]).read_only(),
    networked(&["credential", "set"]).generic_json(),
    networked(&["credential", "rm"]).generic_json(),
    networked(&["credential", "list"]).read_only(),
    networked(&["release", "list"]).read_only(),
    networked(&["release", "rollback"]).generic_json(),
    networked(&["workflow", "list"]).read_only(),
    networked(&["workflow", "show"]).read_only(),
    networked(&["workflow", "retry"])
        .dry_run()
        .non_destructive(),
    networked(&["workflow", "cancel"]).dry_run(),
    networked(&["deploy"]).dry_run(),
    networked(&["delete"]).dry_run().generic_json(),
    networked(&["start"]).dry_run().generic_json(),
    networked(&["stop"]).dry_run().generic_json(),
    networked(&["scale"]).dry_run().generic_json(),
];

pub fn for_path(path: &[&str]) -> Option<&'static CommandPolicy> {
    POLICIES.iter().find(|policy| policy.path == path)
}

pub fn resolve(matches: &clap::ArgMatches, version: bool) -> Option<&'static CommandPolicy> {
    if version {
        return for_path(&["version"]);
    }
    let path: Vec<_> = std::iter::successors(matches.subcommand(), |(_, sub)| sub.subcommand())
        .map(|(name, _)| name)
        .collect();
    // clap captures a development command such as `dev vite` as an external subcommand.
    for_path(&path).or_else(|| match path.as_slice() {
        ["dev", _] => for_path(&["dev"]),
        _ => None,
    })
}

#[cfg(test)]
pub fn supports_dry_run(path: &[&str]) -> bool {
    for_path(path).is_some_and(CommandPolicy::exposes_dry_run_argument)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use clap::CommandFactory;
    use std::collections::BTreeSet;

    fn collect_paths(
        command: &clap::Command,
        path: &mut Vec<String>,
        paths: &mut BTreeSet<String>,
    ) {
        if !path.is_empty() && !command.is_subcommand_required_set() {
            paths.insert(path.join(" "));
        }
        for child in command
            .get_subcommands()
            .filter(|child| child.get_name() != "help")
        {
            path.push(child.get_name().to_owned());
            collect_paths(child, path, paths);
            path.pop();
        }
    }

    #[test]
    fn every_runnable_cli_path_has_exactly_one_policy() {
        let mut cli = Cli::command();
        cli.build();
        let mut paths = BTreeSet::new();
        collect_paths(&cli, &mut Vec::new(), &mut paths);
        let policies: BTreeSet<_> = POLICIES
            .iter()
            .map(|policy| policy.path.join(" "))
            .collect();
        assert_eq!(policies.len(), POLICIES.len(), "duplicate command policy");
        assert_eq!(paths, policies);
    }

    #[test]
    fn resolves_canonical_names_external_commands_and_version_override() {
        for (args, expected) in [
            (
                &["tako", "network", "server", "ls"][..],
                "network server list",
            ),
            (&["tako", "creds"], "credential"),
            (&["tako", "dev", "vite", "dev"], "dev"),
            (&["tako", "dev", "ls"], "dev list"),
            (&["tako", "--version", "deploy"], "version"),
        ] {
            let matches = Cli::command().try_get_matches_from(args).unwrap();
            let policy = resolve(&matches, matches.get_flag("version")).unwrap();
            assert_eq!(policy.path.join(" "), expected);
        }
    }

    #[test]
    fn activation_requires_explicit_network_access() {
        for name in ["init", "dev", "generate", "run", "build", "preview", "mcp"] {
            assert!(!for_path(&[name]).unwrap().activates_identity(), "{name}");
        }
        for name in ["deploy", "ssh", "status"] {
            assert!(for_path(&[name]).unwrap().activates_identity(), "{name}");
        }
    }

    #[test]
    fn kv_previews_and_reads_are_allowed_without_enabling_writes() {
        for command in ["backup", "restore", "import", "export", "get", "backups"] {
            assert!(
                for_path(&["kv", command]).unwrap().allows_dry_run(),
                "{command}"
            );
        }
        for command in ["put", "delete-key"] {
            assert!(
                !for_path(&["kv", command]).unwrap().allows_dry_run(),
                "{command}"
            );
        }
    }

    #[test]
    fn leaves_results_to_streaming_and_structured_handlers() {
        for path in [
            &["dev"][..],
            &["logs"],
            &["mcp"],
            &["run"],
            &["preview"],
            &["secret", "clear"],
            &["secret", "list"],
            &["credential"],
            &["credential", "list"],
            &["release", "list"],
            &["network", "server", "list"],
            &["deploy"],
        ] {
            assert!(!for_path(path).unwrap().emits_generic_json(), "{path:?}");
        }
        for command in ["upgrade", "reload", "revoke"] {
            assert!(
                for_path(&["network", "server", command])
                    .unwrap()
                    .emits_generic_json()
            );
        }
    }
}
