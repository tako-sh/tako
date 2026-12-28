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
        let homes = keys
            .iter()
            .map(|key| inventory_home(&inventory, key))
            .collect::<Result<Vec<_>, _>>()?;
        let mut last = None;
        for home in &homes {
            let request = match command {
                BrokerCommand::Create => Command::CreateBroker,
                BrokerCommand::Status => Command::BrokerStatus,
            };
            let mut value: serde_json::Value = match send(home, request).await {
                Ok(data) => data,
                Err(e) => {
                    last = Some(e);
                    continue;
                }
            };
            // Raft IDs exceed JavaScript's safe integer range. Report
            // device IDs from the directory, or the exact hex prefix for
            // a host that is no longer in the inventory.
            let device = |v: &mut serde_json::Value| {
                if let Some(id) = v.as_u64() {
                    let prefix = format!("{id:016x}");
                    *v = homes
                        .iter()
                        .find(|h| h.device_id.starts_with(&prefix))
                        .map(|h| h.device_id.clone())
                        .unwrap_or(prefix)
                        .into();
                }
            };
            for field in ["hosts", "voters", "learners"] {
                if let Some(ids) = value[field].as_array_mut() {
                    ids.iter_mut().for_each(device);
                }
            }
            device(&mut value["leader"]);
            if ctx.ui.mode.json {
                value["command"] = match command {
                    BrokerCommand::Status => "broker status",
                    BrokerCommand::Create => "broker create",
                }
                .into();
                value["ok"] = true.into();
                value["network"] = network.id.clone().into();
                value["server"] = home.name.clone().into();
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
            let hostname = value["hostname"]
                .as_str()
                .ok_or("missing broker hostname")?;
            output::info(&format!(
                "{hostname} · NATS JetStream · {phase} · {readiness}"
            ));
            output::info(&format!(
                "Replicas {replicas} · Control voters {voters} · Observed by {}",
                home.name
            ));
            if let Some(ids) = value["hosts"].as_array().filter(|ids| !ids.is_empty()) {
                let labels = ids
                    .iter()
                    .filter_map(|v| v.as_str())
                    .map(|id| {
                        homes
                            .iter()
                            .find(|h| h.device_id == id)
                            .map_or(id, |h| h.name.as_str())
                    })
                    .collect::<Vec<_>>();
                output::info(&format!("Hosts {}", labels.join(", ")));
            }
            if let Some(current) = value["probe_replicas"].as_u64() {
                let detail = format!("Broker health · {current}/{replicas} replicas current");
                if current < replicas as u64 {
                    output::warning(&detail);
                } else {
                    output::info(&detail);
                }
            }
            if let Some(error) = value["error"].as_str() {
                output::info(error);
            }
            return Ok(());
        }
        Err(last.unwrap_or_else(|| "No network servers available.".into()))
    })
}
