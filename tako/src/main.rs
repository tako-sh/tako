mod cli;
mod command_policy;
mod commands;
mod context;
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
mod task_events;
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
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__tako-builder-helper"))
    {
        tako_builder::helper_main();
    }
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new(
            commands::deploy::PreviewOptions::BUILD_HELPER,
        ))
    {
        let result = commands::deploy::PreviewOptions::build_archive();
        if let Err(error) = serde_json::to_writer(std::io::stdout().lock(), &result) {
            eprintln!("{error}");
            std::process::exit(1);
        }
        return;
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
    let matches = Cli::command().get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());

    let policy = command_policy::resolve(&matches, cli.version);
    let ctx = context::Ctx::new(&cli, policy);
    output::install_renderer(ctx.ui.mode);

    // Hide cursor for the entire process lifetime when running in interactive
    // pretty mode. Individual prompts (text fields) temporarily show it while
    // the user is typing. The Ctrl-C handler and exit paths restore it.
    if ctx.is_pretty_interactive() {
        crate::output::set_cursor_globally_hidden();
    }

    // Commands such as preview own SIGINT while they clean up resources.
    let ignores_sigint = ctx
        .policy
        .is_some_and(|policy| policy.signal == command_policy::SignalPolicy::Ignore);
    if !ignores_sigint {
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
    if cli.verbose || cli.ci || cli.json || ctx.ui.mode.protocol {
        let default_filter = if !cli.verbose && !cli.ci {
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
    let result = cli.run(&ctx);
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
            output::error_stderr(&message);
            if !ctx.ui.mode.protocol
                && ctx.is_json()
                && let Err(json_error) = ctx.ui.json_error(&message)
            {
                output::error_stderr(&json_error.to_string());
            }
        }
        std::process::exit(1);
    }

    crate::output::restore_cursor();
}
