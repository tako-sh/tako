//! Rootless OCI controller and its transient namespace and job entry points.
#[cfg(target_os = "linux")]
mod postgres_ha;
#[cfg(target_os = "linux")]
mod supervision;
#[cfg(not(target_os = "linux"))]
fn main() {
    panic!("tako-runtime requires Linux");
}

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mode = std::env::args()
        .nth(1)
        .ok_or("expected a runtime command")?;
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
        "runtime-enter" => tako_oci::namespaces::enter_runtime().map_err(std::io::Error::other)?,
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
                "runtime" | "runtime-enter" => supervision::watchdog(|| async {
                    tako_oci::client::check_runtime().await.is_ok()
                }),
                "runtime-network" => supervision::watchdog(|| async {
                    tako_oci::network::check_owner(&tako_oci::run_dir())
                        .await
                        .is_ok()
                }),
                _ => {}
            }
            match mode.as_str() {
                "runtime-relay" => tako_compose::native_relay::run(&args)
                    .await
                    .map_err(|e| e.to_string()),
                "runtime-network" => tako_oci::network::serve_owner(&tako_oci::run_dir()).await,
                "runtime" | "runtime-enter" => tako_oci::serve().await,
                "runtime-ctl" if args.first().is_some_and(|v| v == "postgres") => {
                    postgres_ha::run(&args[1..])
                        .await
                        .map_err(|err| err.to_string())
                }
                "runtime-ctl" => tako_oci::control::run(&args).await,
                _ => Err(format!("unknown runtime command: {mode}")),
            }
        })
        .map_err(std::io::Error::other)?;
    Ok(())
}
