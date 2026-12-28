use std::collections::{BTreeMap, HashMap};

use sha2::{Digest, Sha256};

use crate::commands::db::target::{Home, PlannedBinding, inventory_home, resolve_home};
use crate::config::{ServerInventory, TakoToml};
use crate::network::databases::DatabaseRecord;

/// A database tako-server uses on the app's behalf rather than one the app
/// binds for SQL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::commands::deploy) enum Service {
    /// Durable channel replay and Store invalidations.
    Channels,
}

impl Service {
    /// The `[envs.<env>.<table>]` that names the service's database.
    pub(in crate::commands::deploy) fn table(self) -> &'static str {
        match self {
            Self::Channels => "channels",
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Self::Channels => "channel replay",
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            Self::Channels => "channels-",
        }
    }

    fn owner(self, record: &DatabaseRecord) -> Option<&str> {
        match self {
            Self::Channels => record.channel_owner.as_deref(),
        }
    }

    fn configured(self, environment: &crate::config::EnvConfig) -> Option<&str> {
        match self {
            Self::Channels => environment.channels.as_ref().map(|c| c.db.as_str()),
        }
    }
}

/// A generated name is only a lookup key: the directory must also name the owner.
pub(in crate::commands::deploy) fn implicit_name(service: Service, app: &str) -> String {
    let prefix = service.prefix();
    // Prefix, slug, `-` and 16 hex digits fit the 63-character name limit.
    let slug: String = app
        .bytes()
        .take(63 - prefix.len() - 17)
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                char::from(c)
            } else {
                '-'
            }
        })
        .collect();
    format!(
        "{prefix}{slug}-{}",
        hex::encode(&Sha256::digest(app.as_bytes())[..8])
    )
}

/// Where one service's database lives for this deploy.
#[derive(Default)]
pub(in crate::commands::deploy) struct ServicePlan {
    pub binding: Option<PlannedBinding>,
    /// The database is the generated one, not named in `tako.toml`.
    pub implicit: bool,
    /// A deploy-only client found no generated database it could be using.
    /// It cannot create one, so the servers keep the environment's current
    /// binding.
    pub unprovisioned: bool,
}

#[derive(Default)]
pub(in crate::commands::deploy) struct Plan {
    pub sql: HashMap<String, PlannedBinding>,
    /// KV store bindings. They are backed up and granted like databases,
    /// have no migrations, and deploys never create them.
    pub kv: HashMap<String, PlannedBinding>,
    pub replay: ServicePlan,
    /// One creation per database, even if several bindings point at it.
    pub create: BTreeMap<String, Home>,
    record_generated: bool,
}

impl Plan {
    pub(in crate::commands::deploy) fn service(&self, service: Service) -> &ServicePlan {
        match service {
            Service::Channels => &self.replay,
        }
    }

    pub(in crate::commands::deploy) fn generated_bindings_to_record(
        &self,
    ) -> impl Iterator<Item = (&'static str, &str)> {
        [Service::Channels]
            .into_iter()
            .filter(move |_| self.record_generated)
            .filter_map(|service| {
                let plan = self.service(service);
                let binding = plan.binding.as_ref().filter(|_| plan.implicit)?;
                Some((service.table(), binding.database_name.as_str()))
            })
    }

    /// The services' bindings, with the deploy binding name each uses.
    pub(in crate::commands::deploy) fn service_bindings(
        &self,
    ) -> impl Iterator<Item = (&'static str, &PlannedBinding)> {
        self.replay
            .binding
            .iter()
            .map(|binding| (tako_core::CHANNEL_REPLAY_BINDING, binding))
    }
}

#[allow(clippy::too_many_arguments)]
pub(in crate::commands::deploy) fn plan(
    config: &TakoToml,
    servers: &ServerInventory,
    network: &str,
    env: &str,
    app: &str,
    records: &[DatabaseRecord],
    administrator: bool,
    needs_replay: bool,
) -> Result<Plan, String> {
    let environment = &config.envs[env];
    let members = crate::commands::helpers::resolve_network_servers(servers, network, &[], env)?;
    let mut plan = Plan {
        record_generated: administrator && members.len() == 1,
        ..Default::default()
    };
    let sql_names_database = |name: &str| environment.databases.values().any(|db| db == name);

    // Where a database named in this plan lives: its record's server, or a
    // new database on the network's only server for a full client.
    let mut resolve = |name: &str,
                       usage: Option<(Service, bool)>|
     -> Result<PlannedBinding, String> {
        let home = if let Some(record) = records.iter().find(|r| r.name == name) {
            if record.engine != tako_core::DatabaseEngine::Sql {
                return Err(match usage {
                    Some((service, _)) => format!(
                        "'{name}' is a KV store, so it cannot hold {}. Select a SQL database with [envs.{env}.{}].db.",
                        service.noun(),
                        service.table()
                    ),
                    None => format!(
                        "'{name}' is a KV store. Bind it under [envs.{env}].kv instead of db."
                    ),
                });
            }
            match usage {
                Some((service, true)) if service.owner(record) != Some(app) => {
                    return Err(format!(
                        "Database '{name}' is not {app}'s automatically created {} database. Select an intended database explicitly with [envs.{env}.{}].db.",
                        service.noun(),
                        service.table()
                    ));
                }
                None if record.channel_owner.is_some() => {
                    return Err(format!(
                        "Database '{name}' was created for {} and cannot be bound as an app SQL database.",
                        Service::Channels.noun()
                    ));
                }
                _ => {}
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
            let hint = match usage {
                Some((service, true)) => format!(
                    " Then set `db = \"{name}\"` under `[envs.{env}.{}]`.",
                    service.table()
                ),
                _ => String::new(),
            };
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
                "Database '{name}' is not recorded in this network. With full access, choose its home and run {}.{hint} Then deploy with full access to provision its binding.",
                commands.join(" or ")
            ));
        };
        Ok(PlannedBinding::new(
            name,
            home,
            tako_core::DatabaseEngine::Sql,
        ))
    };

    let service = Service::Channels;
    let configured = service.configured(environment);
    let generated = implicit_name(service, app);
    let replay = configured
        .map(str::to_owned)
        .or_else(|| needs_replay.then_some(generated.clone()));
    if let Some(name) = &replay {
        let implicit = configured.is_none();
        if implicit && sql_names_database(&generated) {
            return Err(format!(
                "The generated {} database name '{generated}' is also an app SQL database. Select a database explicitly with [envs.{env}.{}].db.",
                service.noun(),
                service.table()
            ));
        }
        if environment.kv.values().any(|store| store == name) {
            return Err(format!(
                "'{name}' is bound as a KV store in {env}, so it cannot also hold {}. Select another database with [envs.{env}.{}].db.",
                service.noun(),
                service.table()
            ));
        }
    }

    for (binding, name) in &environment.databases {
        plan.sql.insert(binding.clone(), resolve(name, None)?);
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
    if let Some(name) = replay {
        let implicit = configured.is_none();
        plan.replay = if implicit && !administrator {
            // A deploy-only client cannot create or grant the generated
            // database; it asserts nothing and the servers keep the binding
            // a full deploy provisioned.
            ServicePlan {
                binding: None,
                implicit,
                unprovisioned: !records
                    .iter()
                    .any(|r| r.name == name && service.owner(r) == Some(app)),
            }
        } else {
            ServicePlan {
                binding: Some(resolve(&name, Some((service, implicit)))?),
                implicit,
                unprovisioned: false,
            }
        };
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    const APP: &str = "shop/production";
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
    fn record(name: &str, owner: Option<&str>) -> DatabaseRecord {
        DatabaseRecord {
            name: name.into(),
            server: "a".repeat(64),
            generation: "c".repeat(32),
            created_at_unix_secs: 1,
            engine: tako_core::DatabaseEngine::Sql,
            channel_owner: owner.map(str::to_owned),
        }
    }

    #[test]
    fn implicit_creation_and_reuse_require_the_right_directory_identity_and_home() {
        let name = implicit_name(Service::Channels, APP);
        {
            let service = Service::Channels;
            assert_ne!(
                implicit_name(service, "a-b/c"),
                implicit_name(service, "a/b-c")
            );
            assert_ne!(
                implicit_name(service, &format!("{}/a", "x".repeat(60))),
                implicit_name(service, &format!("{}/b", "x".repeat(60)))
            );
            tako_core::validate_database_name(&implicit_name(service, &"X".repeat(100))).unwrap();
        }
        let project = project("db={orders='sales', read='sales'}");
        let placement = |records: &[DatabaseRecord]| {
            plan(
                &project,
                &servers(1),
                NETWORK,
                "production",
                APP,
                records,
                true,
                true,
            )
        };
        let first = placement(&[]).unwrap();
        assert_eq!(first.create.len(), 2);
        assert_eq!(first.sql.len(), 2);
        assert_eq!(
            first.generated_bindings_to_record().collect::<Vec<_>>(),
            [("channels", name.as_str())]
        );
        assert_eq!(first.replay.binding.unwrap().database_name, name);
        let existing = [record(&name, Some(APP)), record("sales", None)];
        assert!(placement(&existing).unwrap().create.is_empty());
        for owner in [None, Some("other/production")] {
            assert!(
                placement(&[record(&name, owner)])
                    .err()
                    .unwrap()
                    .contains("not shop/production's")
            );
        }
        let mut moved = existing.clone();
        moved[0].server = "e".repeat(64);
        assert!(
            placement(&moved)
                .err()
                .unwrap()
                .contains("not a trusted server")
        );
    }

    #[test]
    fn one_deploy_target_in_a_larger_network_does_not_choose_placement() {
        let project = project("");
        let missing = plan(
            &project,
            &servers(2),
            NETWORK,
            "production",
            APP,
            &[],
            true,
            true,
        )
        .err()
        .unwrap();
        let name = implicit_name(Service::Channels, APP);
        for server in ["east", "west"] {
            assert!(missing.contains(&format!(
                "tako db create {name} --server {server} --network {NETWORK}"
            )));
        }
        assert!(missing.contains("[envs.production.channels]"));
        let mut admin_created = record(&name, None);
        admin_created.server = "b".repeat(64);
        let configured = super::tests::project(&format!("[envs.production.channels]\ndb='{name}'"));
        let placement = plan(
            &configured,
            &servers(2),
            NETWORK,
            "production",
            APP,
            &[admin_created],
            true,
            true,
        )
        .unwrap();
        assert!(placement.create.is_empty());
        assert_eq!(placement.replay.binding.unwrap().home.name, "east");
    }

    #[test]
    fn scoped_deploy_requires_explicit_databases_and_only_asserts_provisioned_replay() {
        let name = implicit_name(Service::Channels, APP);
        let scoped = |project: &TakoToml, records: &[DatabaseRecord]| {
            plan(
                project,
                &servers(1),
                NETWORK,
                "production",
                APP,
                records,
                false,
                true,
            )
        };
        // A deploy-only client cannot grant the generated database, so it
        // asserts only an explicit one.
        let found = scoped(&project(""), &[record(&name, Some(APP))]).unwrap();
        assert!(found.create.is_empty() && found.replay.binding.is_none());
        assert!(!found.replay.unprovisioned);
        assert!(scoped(&project(""), &[]).unwrap().replay.unprovisioned);
        let explicit = scoped(
            &project(&format!("[envs.production.channels]\ndb='{name}'")),
            &[record(&name, None)],
        )
        .unwrap();
        assert!(explicit.replay.binding.unwrap().binding.peer_key.is_none());
        for settings in [
            "db={main='orders'}",
            "[envs.production.channels]\ndb='orders'",
        ] {
            assert!(
                scoped(&project(settings), &[])
                    .err()
                    .unwrap()
                    .contains("full access")
            );
        }
    }
    #[test]
    fn kv_stores_are_planned_only_when_they_exist_and_never_hold_replay() {
        let kv = |name: &str| DatabaseRecord {
            engine: tako_core::DatabaseEngine::Kv,
            ..record(name, None)
        };
        let place = |settings: &str, records: &[DatabaseRecord]| {
            plan(
                &project(settings),
                &servers(1),
                NETWORK,
                "production",
                APP,
                records,
                true,
                false,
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
            place("kv={auth='main'}", &[record("main", None)])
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
        // Channel replay needs a SQL database.
        assert!(
            place("channels.db='sessions'", &[kv("sessions")])
                .err()
                .unwrap()
                .contains("cannot hold channel replay")
        );
    }

    #[test]
    fn workflows_use_no_sql_database() {
        for count in [1, 2] {
            let p = plan(
                &project(""),
                &servers(count),
                NETWORK,
                "production",
                APP,
                &[],
                true,
                false,
            )
            .unwrap();
            assert!(p.create.is_empty());
            assert_eq!(p.service_bindings().count(), 0);
            assert_eq!(p.generated_bindings_to_record().count(), 0);
        }
    }
}
