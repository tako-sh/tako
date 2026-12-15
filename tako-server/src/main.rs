mod admin_cli;
#[cfg(not(unix))]
compile_error!("tako-server requires Unix (management commands use Unix sockets).");

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod app_command;
mod boot;
mod channels;
mod compose_runtime;
mod container_runtime;
mod databases;
mod defaults;
mod drain_observer;
mod host_stats;
mod identity;
mod image_worker;
mod instances;
mod isolation;
mod lb;
mod management_auth;
mod management_http;
mod metrics;
mod native_agent;
mod native_channel_client;
mod native_channels;
mod native_control;
mod native_invocation;
#[cfg(target_os = "linux")]
mod native_management;
#[cfg(target_os = "linux")]
mod native_management_listener;
#[cfg(target_os = "linux")]
mod native_management_ownership;
#[cfg(any(target_os = "linux", test))]
mod native_management_policy;
mod native_proxy;
mod native_services;
mod network_bootstrap;
mod operations;
#[cfg(unix)]
mod pairing;
mod paths;
mod process_output;
mod protocol_compatibility;
mod proxy;
mod release;
mod release_command;
mod request_drain;
mod routing;
mod runtime_events;
mod scaling;
mod secret_snapshot;
mod server_state;
mod socket;
mod startup;
mod state_store;
mod tls;
mod unix;

use tako_workflows as workflows;

use crate::boot::install_rustls_crypto_provider;
use clap::Parser;
#[cfg(any(not(debug_assertions), test))]
use serde_json::{Map, Number, Value};
#[cfg(any(not(debug_assertions), test))]
use std::fmt;
use std::path::Path;
#[cfg(any(not(debug_assertions), test))]
use tracing::field::{Field, Visit};
#[cfg(any(not(debug_assertions), test))]
use tracing::{Event, Subscriber};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer as _;
use tracing_subscriber::filter::LevelFilter;
#[cfg(any(not(debug_assertions), test))]
use tracing_subscriber::fmt::FmtContext;
#[cfg(any(not(debug_assertions), test))]
use tracing_subscriber::fmt::format::{FormatEvent, FormatFields, Writer};
#[cfg(any(not(debug_assertions), test))]
use tracing_subscriber::fmt::time::{FormatTime, SystemTime};
use tracing_subscriber::layer::SubscriberExt;
#[cfg(any(not(debug_assertions), test))]
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;

pub(crate) use crate::release::is_private_local_hostname;
pub use server_state::{ServerRuntimeConfig, ServerState};

const DEFAULT_SERVER_LOG_FILTER: &str = "warn";
const SIGNAL_PARENT_ON_READY_ENV: &str = "TAKO_SIGNAL_PARENT_ON_READY";

fn server_version() -> &'static str {
    static VERSION: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        let base = env!("CARGO_PKG_VERSION");
        match option_env!("TAKO_BUILD_SHA") {
            Some(sha) if !sha.trim().is_empty() => {
                let short = &sha.trim()[..sha.trim().len().min(7)];
                format!("{base}-{short}")
            }
            _ => base.to_string(),
        }
    });
    &VERSION
}

#[cfg(any(not(debug_assertions), test))]
#[derive(Clone)]
struct ServerJsonLogFormat {
    server_version: &'static str,
    pid: u32,
}

#[cfg(any(not(debug_assertions), test))]
impl ServerJsonLogFormat {
    fn new(server_version: &'static str, pid: u32) -> Self {
        Self {
            server_version,
            pid,
        }
    }
}

#[cfg(any(not(debug_assertions), test))]
impl<S, N> FormatEvent<S, N> for ServerJsonLogFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let mut timestamp = String::new();
        SystemTime.format_time(&mut Writer::new(&mut timestamp))?;

        let mut fields = Map::new();
        event.record(&mut JsonFieldVisitor {
            fields: &mut fields,
        });

        let mut entry = Map::new();
        entry.insert("timestamp".to_string(), Value::String(timestamp));
        entry.insert(
            "level".to_string(),
            Value::String(event.metadata().level().to_string()),
        );
        entry.insert(
            "server_version".to_string(),
            Value::String(self.server_version.to_string()),
        );
        entry.insert("pid".to_string(), Value::Number(Number::from(self.pid)));
        entry.insert("fields".to_string(), Value::Object(fields));

        let line = serde_json::to_string(&Value::Object(entry)).map_err(|_| fmt::Error)?;
        writeln!(writer, "{line}")
    }
}

#[cfg(any(not(debug_assertions), test))]
struct JsonFieldVisitor<'a> {
    fields: &'a mut Map<String, Value>,
}

#[cfg(any(not(debug_assertions), test))]
impl JsonFieldVisitor<'_> {
    fn insert(&mut self, field: &Field, value: Value) {
        self.fields.insert(field.name().to_string(), value);
    }
}

#[cfg(any(not(debug_assertions), test))]
impl Visit for JsonFieldVisitor<'_> {
    fn record_f64(&mut self, field: &Field, value: f64) {
        if let Some(number) = Number::from_f64(value) {
            self.insert(field, Value::Number(number));
        } else {
            self.insert(field, Value::String(value.to_string()));
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.insert(field, Value::Number(Number::from(value)));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.insert(field, Value::Number(Number::from(value)));
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        match i64::try_from(value) {
            Ok(value) => self.record_i64(field, value),
            Err(_) => self.insert(field, Value::String(value.to_string())),
        }
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        match u64::try_from(value) {
            Ok(value) => self.record_u64(field, value),
            Err(_) => self.insert(field, Value::String(value.to_string())),
        }
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.insert(field, Value::Bool(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.insert(field, Value::String(value.to_string()));
    }

    fn record_bytes(&mut self, field: &Field, value: &[u8]) {
        self.insert(field, Value::String(format!("{value:02x?}")));
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.insert(field, Value::String(value.to_string()));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.insert(field, Value::String(format!("{value:?}")));
    }
}

/// Tako Server - Application runtime and proxy
#[derive(Parser)]
#[command(name = "tako-server")]
#[command(version = server_version())]
#[command(about = "Tako Server - Application runtime and proxy")]
pub struct Args {
    #[command(subcommand)]
    pub command: Option<admin_cli::ServerCommand>,

    /// Unix socket path for management commands
    #[arg(long)]
    pub socket: Option<String>,

    /// Send one JSON request from stdin to the management socket and print its reply
    #[arg(long)]
    pub socket_request: bool,

    /// HTTP port
    #[arg(long = "http-port", default_value_t = 80)]
    pub http_port: u16,

    /// HTTPS port
    #[arg(long = "https-port", default_value_t = 443)]
    pub https_port: u16,

    /// Use Let's Encrypt staging environment
    #[arg(long)]
    pub acme_staging: bool,

    /// Data directory for apps and certificates
    #[arg(long, global = true)]
    pub data_dir: Option<String>,

    /// Print the configured server name, or update it and exit.
    #[arg(long, hide = true, num_args = 0..=1, value_name = "NAME")]
    pub server_name: Option<Option<String>>,

    /// Run the separately supervised native network agent.
    #[arg(long, conflicts_with = "network_bootstrap")]
    pub network_agent: bool,

    /// Prepare or enroll a native server through an authenticated operator session.
    #[arg(long, hide = true)]
    pub network_bootstrap: bool,

    /// Disable ACME (use self-signed or manual certificates only)
    #[arg(long)]
    pub no_acme: bool,

    /// Certificate renewal check interval in hours (default: 12)
    #[arg(long, default_value_t = 12)]
    pub renewal_interval_hours: u64,

    /// Run as a hot standby: serve traffic with minimal scaling (max 1 instance
    /// per app), skip management socket and ACME. Monitors the primary
    /// server's socket — promotes to full mode if primary is unavailable,
    /// shuts down gracefully when primary comes back.
    #[arg(long)]
    pub standby: bool,

    /// Prometheus metrics port (default: 9898, set to 0 to disable)
    #[arg(long, default_value_t = 9898)]
    pub metrics_port: u16,

    /// Private host/IP to bind remote management HTTP on (port 9844).
    #[arg(long)]
    pub management_host: Option<String>,

    /// Run the isolated image transform worker protocol on stdin/stdout.
    #[arg(long, hide = true)]
    pub image_worker: bool,

    /// Validate active app releases against this server's protocol and exit.
    #[arg(long, hide = true)]
    pub check_protocol_compatibility: bool,

    /// Protocol version expected by the invoking Tako CLI.
    #[arg(long, hide = true)]
    pub expected_protocol_version: Option<u32>,

    /// Allow the compatibility check to continue after a protocol mismatch.
    #[arg(long, hide = true)]
    pub allow_incompatible_protocol: bool,
}

fn run_protocol_compatibility_mode(args: &Args) -> Result<(), String> {
    let data_dir = args
        .data_dir
        .as_deref()
        .ok_or_else(|| "Protocol compatibility mode requires --data-dir <path>".to_string())?;
    let expected_protocol_version = args.expected_protocol_version.ok_or_else(|| {
        "Protocol compatibility mode requires --expected-protocol-version <version>".to_string()
    })?;
    protocol_compatibility::validate_expected_server_protocol(
        expected_protocol_version,
        args.allow_incompatible_protocol,
    )?;
    protocol_compatibility::validate_active_release_protocols(
        Path::new(data_dir),
        args.allow_incompatible_protocol,
    )
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(target_os = "linux")]
    if let Some(mode) = std::env::args().nth(1)
        && matches!(
            mode.as_str(),
            "runtime"
                | "runtime-enter"
                | "runtime-exec"
                | "runtime-relay"
                | "runtime-network"
                | "runtime-record"
                | "runtime-ctl"
        )
    {
        let args = std::env::args().skip(2).collect::<Vec<_>>();
        // Enter the owner namespaces before starting any runtime threads.
        match mode.as_str() {
            "runtime-record" => {
                return tako_oci::task::record(&args).map_err(|e| std::io::Error::other(e).into());
            }
            "runtime-exec" => {
                return tako_oci::namespaces::exec_in_owner(&args)
                    .map_err(|e| std::io::Error::other(e).into());
            }
            "runtime-enter" if args == ["--probe"] => return Ok(()),
            "runtime-enter" => {
                tako_oci::namespaces::enter_runtime().map_err(std::io::Error::other)?
            }
            _ => {}
        }
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .init();
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        executor
            .block_on(async {
                match mode.as_str() {
                    "runtime-relay" => tako_compose::native_relay::run(&args)
                        .await
                        .map_err(|e| e.to_string()),
                    "runtime-network" => tako_oci::network::serve_owner(&tako_oci::run_dir()).await,
                    "runtime" | "runtime-enter" => tako_oci::serve().await,
                    _ => tako_oci::control::run(&args).await,
                }
            })
            .map_err(std::io::Error::other)?;
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if std::env::args().nth(1).as_deref() == Some("--provision-app") {
        return isolation::run_helper(&std::env::args().skip(2).collect::<Vec<_>>())
            .map_err(|error| std::io::Error::other(error).into());
    }
    let args = Args::parse();
    if args.socket_request {
        socket::request(args.socket)?;
        return Ok(());
    }
    install_rustls_crypto_provider();
    if let Some(name) = &args.server_name {
        let data_dir = Path::new(args.data_dir.as_deref().unwrap_or("/opt/tako"));
        println!("{}", boot::server_name(data_dir, name.as_deref())?);
        return Ok(());
    }
    if let Some(command) = &args.command {
        return admin_cli::run(
            command,
            Path::new(args.data_dir.as_deref().unwrap_or("/opt/tako")),
        );
    }
    if args.network_bootstrap {
        let data_dir = args.data_dir.as_deref().unwrap_or("/opt/tako");
        return network_bootstrap::run(Path::new(data_dir));
    }
    if args.image_worker {
        image_worker::run_stdio().map_err(std::io::Error::other)?;
        return Ok(());
    }

    // Initialize tracing with a non-blocking writer so log I/O never stalls
    // Tokio worker threads (critical under high request volume / DDoS).
    let (non_blocking, _guard) = tracing_appender::non_blocking(std::io::stdout());
    let stdout_filter = || {
        EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| EnvFilter::new(DEFAULT_SERVER_LOG_FILTER))
    };

    #[cfg(debug_assertions)]
    tracing_subscriber::registry()
        .with(instances::app_log_tracing_layer().with_filter(LevelFilter::INFO))
        .with(
            tracing_subscriber::fmt::layer()
                .json()
                .with_target(false)
                .with_writer(non_blocking)
                .with_filter(stdout_filter()),
        )
        .init();

    #[cfg(not(debug_assertions))]
    tracing_subscriber::registry()
        .with(instances::app_log_tracing_layer().with_filter(LevelFilter::INFO))
        .with(
            tracing_subscriber::fmt::layer()
                .event_format(ServerJsonLogFormat::new(
                    server_version(),
                    std::process::id(),
                ))
                .with_writer(non_blocking)
                .with_filter(stdout_filter()),
        )
        .init();

    if args.check_protocol_compatibility {
        run_protocol_compatibility_mode(&args)?;
        return Ok(());
    }
    if args.network_agent {
        #[cfg(not(target_os = "linux"))]
        return Err("The native network agent requires a Linux server".into());
        #[cfg(target_os = "linux")]
        {
            let data_dir = args.data_dir.as_deref().unwrap_or("/opt/tako");
            tokio::runtime::Runtime::new()?.block_on(native_agent::run(Path::new(data_dir)))?;
            return Ok(());
        }
    }
    startup::run(args)
}

#[cfg(test)]
mod tests;
