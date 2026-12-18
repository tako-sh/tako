mod cli;
mod commands;
mod database_migrations;
mod dev_server_client;
mod github;
mod keychain;
mod local_databases;
mod management_http;
mod network;
mod output;
mod paths;
mod release_trust;
pub mod shell;
mod telemetry;
mod ui;

// Internal modules (moved from tako-core)
pub mod app;
pub mod build;
pub mod config;
pub mod crypto;
pub mod dev;
pub mod ssh;
pub mod validation;

use clap::{CommandFactory, FromArgMatches};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;

use cli::Cli;

fn main() {
    if std::env::var_os("TAKO_BUILDER_HELPER_REQUEST").is_some() {
        tako_builder::helper_main();
    }
    // SAFETY: nothing else runs yet, so no other thread reads the environment.
    unsafe { network::identity::take_from_env() };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new(network::wireguard::HELPER_COMMAND))
    {
        network::wireguard::helper_main();
    }
    // OpenSSH's private stdio transport must not emit CLI UI or telemetry on stdout.
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new(network::ssh_tunnel::PROXY_COMMAND))
    {
        network::ssh_tunnel::proxy_main();
    }
    // Parse CLI arguments early so we can configure logging/output.
    // SAFETY: the CLI has not started worker threads yet.
    unsafe { std::env::set_var("TAKO_BUILDER_HELPER_READY", "1") };
    let matches = Cli::command().get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());

    crate::output::set_verbose(cli.verbose);
    crate::output::set_json(cli.json);
    let mcp = matches!(cli.command, Some(cli::Commands::Mcp));
    crate::output::set_ci(cli.ci || cli.json || mcp);
    crate::output::set_dry_run(cli.dry_run);

    // Hide cursor for the entire process lifetime when running in interactive
    // pretty mode. Individual prompts (text fields) temporarily show it while
    // the user is typing. The Ctrl-C handler and exit paths restore it.
    if crate::output::is_pretty() && crate::output::is_interactive() {
        crate::output::set_cursor_globally_hidden();
    }

    // Preview owns SIGINT while it takes down its Docker resources.
    if !matches!(cli.command, Some(cli::Commands::Preview(_))) {
        ctrlc::set_handler(|| {
            crate::output::restore_cursor();
            crate::output::clear_interrupt_output();
            let handled_in_ui =
                crate::ui::interrupt_with_message(crate::output::OPERATION_CANCELLED);
            let finalized_ui = crate::ui::finalize_active_session();
            if !handled_in_ui && !finalized_ui {
                crate::ui::cleanup_on_interrupt();
                crate::output::operation_cancelled();
            }
            crate::telemetry::flush();
            std::process::exit(130);
        })
        .expect("failed to install Ctrl-C handler");
    }

    // Tracing subscriber: only installed in verbose/CI/JSON mode.
    // In normal mode, tracing calls are no-ops (no subscriber).
    // JSON-only keeps stderr for errors so stdout stays parseable.
    if cli.verbose || cli.ci || cli.json {
        let default_filter = if cli.json && !cli.verbose && !cli.ci {
            "tako=error,rustls=off,error"
        } else {
            "tako=trace,rustls=off,warn"
        };
        let fmt_layer = tracing_subscriber::fmt::layer()
            .with_target(false)
            .with_writer(std::io::stderr)
            .event_format(output::ScopeFormat);

        tracing_subscriber::registry()
            .with(
                EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| EnvFilter::new(default_filter)),
            )
            .with(output::ScopeLayer)
            .with(fmt_layer)
            .init();
    }

    // Run the command
    let result = cli.run(&matches);
    crate::telemetry::flush();
    if let Err(e) = result {
        crate::output::restore_cursor();
        if crate::output::is_operation_cancelled_error(e.as_ref()) {
            let handled_in_ui =
                crate::ui::interrupt_with_message(crate::output::OPERATION_CANCELLED);
            let finalized_ui = crate::ui::finalize_active_session();
            if !handled_in_ui && !finalized_ui {
                crate::output::operation_cancelled();
            }
            std::process::exit(130);
        }
        let _ = crate::ui::finalize_active_session();
        if !crate::output::is_silent_exit_error(e.as_ref()) {
            let message = e.to_string();
            crate::output::error_stderr(&message);
            if !mcp
                && crate::output::is_json()
                && let Err(json_error) = crate::output::json_error(&message)
            {
                crate::output::error_stderr(&json_error.to_string());
            }
        }
        std::process::exit(1);
    }

    crate::output::restore_cursor();
}
