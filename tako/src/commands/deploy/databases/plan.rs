use std::collections::{BTreeMap, HashMap};

use crate::commands::db::target::{Home, PlannedBinding, inventory_home, resolve_home};
use crate::config::{ServerInventory, TakoToml};
use crate::network::databases::DatabaseRecord;

#[derive(Default)]
pub(in crate::commands::deploy) struct Plan {
    pub sql: HashMap<String, PlannedBinding>,
    /// KV store bindings. They are backed up and granted like databases,
    /// have no migrations, and deploys never create them.
    pub kv: HashMap<String, PlannedBinding>,
    /// One creation per database, even if several bindings point at it.
    pub create: BTreeMap<String, Home>,
}

pub(in crate::commands::deploy) fn plan(
    config: &TakoToml,
    servers: &ServerInventory,
    network: &str,
    env: &str,
    records: &[DatabaseRecord],
    administrator: bool,
) -> Result<Plan, String> {
    let environment = &config.envs[env];
    let members = crate::commands::helpers::resolve_network_servers(servers, network, &[], env)?;
    let mut plan = Plan::default();
    // Where a database named in this plan lives: its record's server, or a
    // new database on the network's only server for a full client.
    let mut resolve = |name: &str| -> Result<PlannedBinding, String> {
        let home = if let Some(record) = records.iter().find(|r| r.name == name) {
            if record.engine != tako_core::DatabaseEngine::Sql {
                return Err(format!(
                    "'{name}' is a KV store. Bind it under [envs.{env}].kv instead of db."
                ));
            }
            let home = resolve_home(servers, network, &record.server, env)
                .map_err(|error| format!("The server of database '{name}': {error}"))?;
            if home.device_id != record.server {
                return Err(format!(
                    "Database '{name}' has no valid server device ID in the network directory."
                ));
            }
            home
        } else if let [key] = members.as_slice()
            && administrator
        {
            let home = inventory_home(servers, key)?;
            plan.create.insert(name.to_owned(), home.clone());
            home
        } else {
            let mut commands = Vec::new();
            for key in &members {
                let home = inventory_home(servers, key)?;
                // Names can be ambiguous; device IDs never are.
                let selector = if resolve_home(servers, network, &home.name, env).is_ok() {
                    home.name
                } else {
                    home.device_id
                };
                commands.push(format!(
                    "`tako db create {name} --server {selector} --network {network}`"
                ));
            }
            return Err(format!(
                "Database '{name}' is not recorded in this network. With full access, choose its home and run {}. Then deploy with full access to provision its binding.",
                commands.join(" or ")
            ));
        };
        Ok(PlannedBinding::new(
            name,
            home,
            tako_core::DatabaseEngine::Sql,
        ))
    };

    for (binding, name) in &environment.databases {
        plan.sql.insert(binding.clone(), resolve(name)?);
    }
    // The network administrator creates shared namespaces independently of deployments.
    for (binding, name) in &environment.kv {
        let record = records.iter().find(|r| &r.name == name).ok_or_else(|| {
            format!(
                "KV store '{name}', bound as '{binding}' in {env}, does not exist in this network. Create it with `tako kv create {name}`, or run `tako kv list` to see the network's KV stores."
            )
        })?;
        if record.engine != tako_core::DatabaseEngine::Kv {
            return Err(format!(
                "'{name}', bound as '{binding}' under kv in {env}, is a SQL database. Bind it under db instead."
            ));
        }
        let home = resolve_home(servers, network, &record.server, env)
            .map_err(|error| format!("The server of KV store '{name}': {error}"))?;
        if home.device_id != record.server {
            return Err(format!(
                "KV store '{name}' has no valid server device ID in the network directory."
            ));
        }
        plan.kv.insert(
            binding.clone(),
            PlannedBinding::new(name, home, tako_core::DatabaseEngine::Kv),
        );
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    const NETWORK: &str = "11111111111111111111111111111111";

    fn servers(count: usize) -> ServerInventory {
        let mut servers = ServerInventory::default();
        for (server, digit) in [("west", "a"), ("east", "b")].iter().take(count) {
            servers.servers.insert(
                server.to_string(),
                crate::config::ServerEntry {
                    native: Some(crate::management_http::NativeTarget {
                        network: crate::config::LocalNetwork {
                            id: NETWORK.into(),
                            alias: "fleet".into(),
                            name: "fleet".into(),
                            device: "f".repeat(64),
                        },
                        server_name: server.parse().unwrap(),
                        server_id: digit.repeat(64).parse().unwrap(),
                    }),
                    ..Default::default()
                },
            );
        }
        servers
    }
    fn project(settings: &str) -> TakoToml {
        TakoToml::parse(&format!(
            "name='shop'\n[envs.production]\nservers=['west']\nroute='shop.example.com'\n{settings}"
        ))
        .unwrap()
    }
    fn record(name: &str) -> DatabaseRecord {
        DatabaseRecord {
            name: name.into(),
            server: "a".repeat(64),
            generation: "c".repeat(32),
            created_at_unix_secs: 1,
            engine: tako_core::DatabaseEngine::Sql,
        }
    }

    #[test]
    fn database_placement_is_independent_of_channel_usage() {
        let cfg = project("db={orders='sales',read='sales'}");
        let plan_for = |count, admin, records: &[DatabaseRecord]| {
            plan(&cfg, &servers(count), NETWORK, "production", records, admin)
        };
        let p = plan_for(1, true, &[]).unwrap();
        assert_eq!(p.sql.len(), 2);
        assert_eq!(p.create.len(), 1);
        assert!(plan_for(1, false, &[]).is_err());
        assert!(
            plan_for(2, true, &[])
                .err()
                .unwrap()
                .contains("tako db create sales")
        );
        let existing = plan_for(2, false, &[record("sales")]).unwrap();
        assert!(existing.create.is_empty());
    }
    #[test]
    fn kv_stores_are_planned_only_when_they_exist_and_never_hold_replay() {
        let kv = |name: &str| DatabaseRecord {
            engine: tako_core::DatabaseEngine::Kv,
            ..record(name)
        };
        let place = |settings: &str, records: &[DatabaseRecord]| {
            plan(
                &project(settings),
                &servers(1),
                NETWORK,
                "production",
                records,
                true,
            )
        };
        // A KV binding names an existing store and is planned apart from SQL.
        let planned = place("kv={auth='sessions'}", &[kv("sessions")]).unwrap();
        assert_eq!(
            planned.kv["auth"].binding.engine,
            tako_core::DatabaseEngine::Kv
        );
        assert!(planned.sql.is_empty() && planned.create.is_empty());
        // Deploys never create KV stores, even on a one-server network.
        assert!(
            place("kv={auth='sessions'}", &[])
                .err()
                .unwrap()
                .contains("tako kv create sessions")
        );
        // Each kind of binding names a record of its own kind.
        assert!(
            place("kv={auth='main'}", &[record("main")])
                .err()
                .unwrap()
                .contains("is a SQL database")
        );
        assert!(
            place("db={main='sessions'}", &[kv("sessions")])
                .err()
                .unwrap()
                .contains("is a KV store")
        );
    }

    #[test]
    fn broker_resources_do_not_provision_sql_databases() {
        for count in [1, 2] {
            let p = plan(
                &project(""),
                &servers(count),
                NETWORK,
                "production",
                &[],
                true,
            )
            .unwrap();
            assert!(p.create.is_empty() && p.sql.is_empty() && p.kv.is_empty());
        }
    }
}
