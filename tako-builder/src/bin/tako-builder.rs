use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

use clap::{Parser, Subcommand};
use tako_builder::{
    BuildOptions, NetworkMode, Platform, Result, build, export_docker_archive, export_oci_layout,
    export_tako_bundle,
};

#[derive(Parser)]
#[command(
    name = "tako-builder",
    version,
    about = "Native daemonless Linux image builder"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Build a Linux image from a Dockerfile
    Build(BuildArgs),
}

#[derive(Parser)]
struct BuildArgs {
    /// Build context directory
    #[arg(default_value = ".")]
    context: PathBuf,

    /// Dockerfile path (default: <context>/Dockerfile)
    #[arg(short = 'f', long = "file")]
    file: Option<PathBuf>,

    /// Target platform: linux/amd64 or linux/arm64
    #[arg(long)]
    platform: Option<String>,

    /// Target build stage
    #[arg(long)]
    target: Option<String>,

    /// Build argument KEY=VALUE (repeatable)
    #[arg(long = "build-arg")]
    build_arg: Vec<String>,

    /// Execute RUN steps without a build cache
    #[arg(long)]
    no_cache: bool,

    /// Re-resolve mutable base image tags
    #[arg(long)]
    pull: bool,

    /// Network mode for RUN: default or none
    #[arg(long, default_value = "default")]
    network: String,

    /// Image tag used in OCI layout or Docker archive annotations
    #[arg(short = 't', long)]
    tag: Option<String>,

    /// Export an OCI image layout into this directory
    #[arg(long)]
    oci: Option<PathBuf>,

    /// Export a Docker-save compatible archive to this file
    #[arg(long)]
    docker_tar: Option<PathBuf>,

    /// Export a Tako release image bundle into this staging directory
    #[arg(long)]
    tako_bundle: Option<PathBuf>,

    /// Override builder cache/store root
    #[arg(long)]
    store: Option<PathBuf>,

    /// Capture RUN output and report its tail on failure instead of streaming
    #[arg(long)]
    capture_output: bool,

    /// Per-RUN timeout in seconds (default 1800; 0 disables)
    #[arg(long = "run-timeout")]
    run_timeout_secs: Option<u64>,

    /// Push the built image to a tagged registry repository
    #[arg(long, value_name = "REGISTRY/NAME:TAG")]
    push: Option<String>,
}

fn main() {
    if std::env::var_os("TAKO_BUILDER_HELPER_REQUEST").is_some() {
        tako_builder::helper_main();
    }
    // SAFETY: set before any threads are started.
    unsafe { std::env::set_var("TAKO_BUILDER_HELPER_READY", "1") };
    if let Err(error) = run() {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let Command::Build(args) = cli.command;
    let mut build_args = BTreeMap::new();
    for entry in &args.build_arg {
        let (key, value) = entry
            .split_once('=')
            .ok_or_else(|| tako_builder::BuildError::new("--build-arg expects KEY=VALUE"))?;
        if key.is_empty() {
            return Err(tako_builder::BuildError::new(
                "--build-arg has an empty name",
            ));
        }
        build_args.insert(key.to_string(), value.to_string());
    }
    let platform = match &args.platform {
        Some(raw) => Platform::parse(raw)?,
        None => Platform::host(),
    };
    let network = match args.network.as_str() {
        "default" => NetworkMode::Default,
        "none" => NetworkMode::None,
        other => {
            return Err(tako_builder::BuildError::new(format!(
                "unsupported --network value '{other}'"
            )));
        }
    };
    let mut opts = BuildOptions::new(&args.context);
    opts.dockerfile = args.file.clone();
    opts.platform = platform;
    opts.target = args.target.clone();
    opts.build_args = build_args;
    opts.no_cache = args.no_cache;
    opts.pull = args.pull;
    opts.network = network;
    opts.store = args.store.clone();
    opts.capture_output = args.capture_output;
    if let Some(seconds) = args.run_timeout_secs {
        opts.run_timeout_secs = seconds;
    }
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|e| tako_builder::BuildError::new(format!("start runtime: {e}")))?;
    let started = Instant::now();
    let image = runtime.block_on(build(opts))?;
    let elapsed = started.elapsed();
    if let Some(dir) = &args.oci {
        let tag = args
            .tag
            .clone()
            .unwrap_or_else(|| "tako-builder:local".into());
        export_oci_layout(&image, dir, &tag)?;
    }
    if let Some(path) = &args.docker_tar {
        let tags: Vec<String> = args.tag.clone().into_iter().collect();
        export_docker_archive(&image, path, &tags)?;
    }
    if let Some(dir) = &args.tako_bundle {
        export_tako_bundle(&image, dir)?;
    }
    let mut output_id = image.config_id.clone();
    if let Some(repository) = &args.push {
        let reference = tako_builder::ImageRef::parse(repository)?;
        output_id = runtime.block_on(tako_builder::push_images(
            std::slice::from_ref(&image),
            &reference,
        ))?;
        eprintln!(
            "pushed {}@{}",
            repository
                .rsplit_once(':')
                .map_or(repository.as_str(), |(name, _)| name),
            output_id
        );
    }
    eprintln!(
        "built {} ({} layers, {} bytes) in {:.2}s",
        image.config_id,
        image.layers.len(),
        image.layers.iter().map(|l| l.size).sum::<u64>(),
        elapsed.as_secs_f64()
    );
    println!("{output_id}");
    Ok(())
}
