mod crud;
mod native;
mod remove;
mod upgrade;
mod wizard;

pub use wizard::prompt_to_add_server;

use clap::Subcommand;

use crate::context::Ctx;

#[derive(Subcommand)]
pub enum ServerCommands {
    /// Stop new application traffic and drain a server, keeping management available
    Drain {
        device: String,
        #[arg(long, default_value_t = 120, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(0..=3600))]
        timeout: u64,
    },
    /// Resume persisted applications on a drained server
    Resume { device: String },

    /// Pair a Linux server using the one-time token shown by its installer
    Add {
        /// Name of the server in this network
        #[arg(long)]
        name: Option<tako_network::DeviceName>,

        /// Read the pairing token from a pipe instead of the protected prompt
        #[arg(long)]
        token_stdin: bool,

        /// Finish a pairing already started on this workstation, without its token
        #[arg(long, requires = "name", conflicts_with = "token_stdin")]
        resume: bool,
    },

    /// Revoke a server's network membership, keeping its apps and data
    Revoke {
        /// Server name or network/server selector (omit to choose interactively)
        name: Option<String>,

        /// Skip the confirmation prompt
        #[arg(short = 'y', long = "yes")]
        yes: bool,
    },

    /// Remove a server from its network and delete every app and its data there
    #[command(visible_alias = "rm")]
    Remove {
        /// Server name or network/server selector (omit to choose interactively)
        name: Option<String>,

        /// Also uninstall tako-server and its service files
        #[arg(long)]
        uninstall: bool,

        /// Skip confirmation prompts
        #[arg(short = 'y', long = "yes")]
        yes: bool,

        #[command(flatten)]
        ssh: MaintenanceSsh,
    },

    /// List all servers
    #[command(visible_alias = "ls")]
    List,

    /// Reload the HTTP proxy without interrupting traffic
    Reload {
        /// Server name or network/server selector
        name: String,

        /// Force a full service restart with brief downtime
        #[arg(long)]
        force: bool,

        #[command(flatten)]
        ssh: MaintenanceSsh,
    },

    /// Roll out a signed Tako Server release one server at a time
    Upgrade {
        /// Explicitly approve a breaking Tako Server release (excludes database upgrades)
        #[arg(long)]
        allow_breaking: bool,
        /// Server name or network/server selector (omit to upgrade every server in the network)
        name: Option<String>,

        #[command(flatten)]
        ssh: MaintenanceSsh,
    },
}

pub fn run(ctx: &Ctx, cmd: ServerCommands) -> Result<(), Box<dyn std::error::Error>> {
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(run_async(ctx, cmd))
}

async fn run_async(ctx: &Ctx, cmd: ServerCommands) -> Result<(), Box<dyn std::error::Error>> {
    match cmd {
        ServerCommands::Drain { device, timeout } => tokio::task::block_in_place(|| {
            super::network::manage_server(
                ctx.ui,
                &device,
                crate::network::network_flag(),
                tako_core::Command::DrainServer {
                    timeout_seconds: timeout,
                },
            )
        }),
        ServerCommands::Resume { device } => tokio::task::block_in_place(|| {
            super::network::manage_server(
                ctx.ui,
                &device,
                crate::network::network_flag(),
                tako_core::Command::ResumeServer,
            )
        }),
        ServerCommands::Add {
            name,
            token_stdin,
            resume,
        } => {
            wizard::add(
                ctx.ui,
                crate::network::network_flag(),
                name,
                token_stdin,
                resume,
            )
            .await
        }
        ServerCommands::Revoke { name, yes } => {
            crud::revoke_server(ctx, name.as_deref(), crate::network::network_flag(), yes).await
        }
        ServerCommands::Remove {
            name,
            uninstall,
            yes,
            ssh,
        } => {
            let removal = if uninstall {
                remove::Removal::Uninstall
            } else {
                remove::Removal::Reset
            };
            remove::remove_server(
                ctx.ui,
                name.as_deref(),
                crate::network::network_flag(),
                removal,
                yes,
                &ssh,
            )
            .await
        }
        ServerCommands::List => crud::list_servers(ctx.ui).await,
        ServerCommands::Reload { name, force, ssh } => {
            crud::restart_server(ctx.ui, &name, crate::network::network_flag(), force, &ssh).await
        }
        ServerCommands::Upgrade {
            name,
            ssh,
            allow_breaking,
        } => {
            upgrade::upgrade_servers(
                ctx,
                name.as_deref(),
                crate::network::network_flag(),
                &ssh,
                allow_breaking,
            )
            .await
        }
    }
}

/// Workstation overrides for the host's authorized tako SSH account.
#[derive(Default, clap::Args)]
pub struct MaintenanceSsh {
    /// Reach the tako SSH account at this host (defaults to the saved host or server IP)
    #[arg(long, value_name = "HOST")]
    ssh_host: Option<String>,
    /// SSH port (defaults to the enrolled port)
    #[arg(long, value_name = "PORT", value_parser = clap::value_parser!(u16).range(1..))]
    ssh_port: Option<u16>,
    /// SSH private key authorized for the tako account (defaults to the saved key or local SSH identities)
    #[arg(long, value_name = "PATH")]
    ssh_key: Option<std::path::PathBuf>,
}

impl MaintenanceSsh {
    fn apply(&self, server: &mut crate::config::ServerEntry) {
        if let Some(host) = &self.ssh_host {
            server.host.clone_from(host);
        }
        if let Some(port) = self.ssh_port {
            server.port = port;
        }
        if let Some(key) = &self.ssh_key {
            server.key_path = Some(key.clone());
        }
    }
}
