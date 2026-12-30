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
            resolve_devices(&mut value, homes.iter().map(|h| h.device_id.as_str()));
            if ctx.ui.mode.json {
                return ctx
                    .ui
                    .json_result(status_json(value, &command, &network.id, &home.name));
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

pub(super) fn observed_at() -> i64 {
    (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

// Raft IDs exceed JavaScript's safe integer range. Use the directory's
// device ID, or the exact hex prefix if the host has left the network.
fn resolve_devices<'a>(value: &mut serde_json::Value, ids: impl Iterator<Item = &'a str> + Clone) {
    let device = |v: &mut serde_json::Value| {
        if let Some(id) = v.as_u64() {
            let prefix = format!("{id:016x}");
            *v = ids
                .clone()
                .find(|s| s.starts_with(&prefix))
                .unwrap_or(&prefix)
                .into();
        }
    };
    for field in ["hosts", "voters", "learners"] {
        if let Some(ids) = value[field].as_array_mut() {
            ids.iter_mut().for_each(device);
        }
    }
    device(&mut value["leader"]);
    if let Some(source) = value.get_mut("protected_source") {
        device(source);
    }
}

fn status_json(
    mut value: serde_json::Value,
    command: &BrokerCommand,
    network: &str,
    server: &str,
) -> serde_json::Value {
    value["command"] = match command {
        BrokerCommand::Status => "broker status",
        BrokerCommand::Create => "broker create",
    }
    .into();
    value["ok"] = true.into();
    value["observedAt"] = observed_at().into();
    value["network"] = network.into();
    value["server"] = server.into();
    value
}

#[test]
fn status_json_preserves_member_ids_and_identifies_the_observation() {
    let host = "f".repeat(64);
    let network = "a".repeat(32);
    let mut raw = serde_json::json!({
        "hosts": [u64::MAX], "voters": [u64::MAX], "learners": [2],
        "protected_source": u64::MAX,
        "leader": u64::MAX, "hostname":"broker.tako", "phase":"serving",
        "generation":1, "online":true, "probe_replicas":1, "error":null,
    });
    resolve_devices(&mut raw, [host.as_str()].into_iter());
    for (command, name) in [
        (BrokerCommand::Create, "broker create"),
        (BrokerCommand::Status, "broker status"),
    ] {
        let report = status_json(raw.clone(), &command, &network, "edge");
        assert_eq!(report["command"], name);
        assert_eq!(report["network"], network);
        assert_eq!(report["server"], "edge");
        assert!(report["observedAt"].as_i64().unwrap() > 0);
        assert_eq!(report["leader"], host);
        assert_eq!(report["protected_source"], host);
        assert_eq!(report["voters"][0], host);
        assert_eq!(report["hosts"][0], host);
        assert_eq!(report["learners"][0], "0000000000000002");
    }
}
