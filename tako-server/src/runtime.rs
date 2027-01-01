//! Tako's private service relay and PostgreSQL HA commands.
#[cfg(target_os = "linux")]
mod postgres_ha;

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
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            match mode.as_str() {
                "runtime-relay" => tako_compose::native_relay::run(&args).await?,
                "runtime-ctl" if args.first().is_some_and(|v| v == "postgres") => {
                    postgres_ha::run(&args[1..]).await?;
                }
                _ => return Err(format!("unknown runtime command: {mode}").into()),
            }
            Ok(())
        })
}
