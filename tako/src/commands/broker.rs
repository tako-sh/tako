//! The operator creates one network resource. Placement follows membership.
use crate::{
    commands::{
        db::{send, target::inventory_home},
        helpers,
    },
    context::Ctx,
    output,
};
use tako_core::Command;

#[derive(clap::Subcommand)]
pub enum BrokerCommand {
    /// Create the network broker, or wait for the existing broker
    Create,
    /// Show broker readiness, replica placement and control membership
    Status,
}
pub fn run(ctx: &Ctx, command: BrokerCommand) -> Result<(), Box<dyn std::error::Error>> {
    let network = crate::network::resolve_network(ctx.ui, crate::network::network_flag())?;
    if !helpers::is_full_client(&network.id)? {
        return Err("Managing the broker requires full access.".into());
    }
    if matches!(command, BrokerCommand::Create) && ctx.ui.mode.dry_run {
        return super::db::dry_run(
            ctx.ui,
            "Would create the network broker",
            serde_json::json!({"network":network.id,"command":"broker create"}),
        );
    }
    tokio::runtime::Runtime::new()?.block_on(async {
        let inventory =
            helpers::load_management_servers(ctx.ui, Some(vec![network.clone()])).await?;
        let keys = helpers::resolve_network_servers(&inventory, &network.id, &[], "broker")?;
        let mut last = None;
        for key in keys {
            let home = inventory_home(&inventory, &key)?;
            let request = match command {
                BrokerCommand::Create => Command::CreateBroker,
                BrokerCommand::Status => Command::BrokerStatus,
            };
            let value: serde_json::Value = match send(&home, request).await {
                Ok(data) => data,
                Err(e) => {
                    last = Some(e);
                    continue;
                }
            };
            if ctx.ui.mode.json {
                return ctx.ui.json_result(value);
            }
            let phase = value["phase"].as_str().unwrap_or("unknown");
            let replicas = value["hosts"].as_array().map_or(0, Vec::len);
            let voters = value["voters"].as_array().map_or(0, Vec::len);
            let readiness = if value["online"] == true {
                "connected"
            } else {
                "offline"
            };
            output::info(&format!("NATS JetStream · {phase} · {readiness}"));
            output::info(&format!(
                "Replicas {replicas} · Control voters {voters} · Observed by {}",
                home.name
            ));
            if let Some(error) = value["error"].as_str() {
                output::info(error);
            }
            return Ok(());
        }
        Err(last.unwrap_or_else(|| "No network servers available.".into()))
    })
}
