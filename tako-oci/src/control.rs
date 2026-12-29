//! Local service diagnostics and installer operations, restricted to the service UID.
use crate::client;
use std::io::{Read, Write};

pub async fn run(args: &[String]) -> Result<(), String> {
    let (command, args) = args.split_first().ok_or("Missing runtime operation")?;
    match (command.as_str(), args) {
        ("check", []) => client::check_runtime().await?,
        ("backend", []) => println!("{}", client::runtime_backend().await?),
        ("list", []) => println!("{}", serde_json::Value::Array(client::list(&[]).await?)),
        ("inspect", [id]) => {
            let value = client::inspect(id).await?;
            if value.is_null() {
                return Err("No such task".into());
            }
            println!("{value}");
        }
        ("image", [reference]) => println!("{}", client::inspect_image(reference).await?),
        ("image-remove", [reference]) => client::remove_image(reference).await?,
        ("stop", [id]) => client::stop(id, 10).await?,
        ("remove", [id]) => client::remove(id).await?,
        ("reset", []) => {
            for task in client::list(&["sh.tako.managed=true".into()]).await? {
                let id = task["id"].as_str().ok_or("Invalid task ID")?;
                client::stop(id, task["stop_timeout"].as_u64().unwrap_or(10)).await?;
                client::remove(id).await?;
            }
        }
        ("exec", args) => {
            let mut data = Vec::new();
            let args = if let [flag, rest @ ..] = args
                && flag == "--stdin"
            {
                std::io::stdin()
                    .take(65537)
                    .read_to_end(&mut data)
                    .map_err(|e| e.to_string())?;
                rest
            } else {
                args
            };
            let (id, argv) = args.split_first().ok_or("Missing task ID")?;
            let result = client::exec(id, argv, data).await?;
            print!("{}", result["stdout"].as_str().unwrap_or_default());
            eprint!("{}", result["stderr"].as_str().unwrap_or_default());
            if result["exit_code"] != 0 {
                let _ = std::io::stdout().flush();
                std::process::exit(result["exit_code"].as_i64().unwrap_or(1) as i32)
            }
        }
        ("logs", [id]) => {
            for stderr in [false, true] {
                let mut stream = client::log_stream(id, stderr, false).await?;
                if stderr {
                    tokio::io::copy(&mut stream, &mut tokio::io::stderr()).await
                } else {
                    tokio::io::copy(&mut stream, &mut tokio::io::stdout()).await
                }
                .map_err(|e| e.to_string())?;
            }
        }
        _ => return Err("Unknown runtime operation or invalid arguments".into()),
    }
    Ok(())
}
