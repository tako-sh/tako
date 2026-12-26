use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::ComposeRuntime;

pub(crate) const JOB_LABEL: &str = "sh.tako.compose.job";
pub(crate) const SERVICE_LABEL: &str = "sh.tako.compose.service";
pub(crate) const SLOT_LABEL: &str = "sh.tako.compose.slot";
pub(crate) const FINGERPRINT_LABEL: &str = "sh.tako.compose.fingerprint";
pub(crate) const RELEASE_LABEL: &str = "sh.tako.compose.release";
pub(crate) const DEPENDENCIES_LABEL: &str = "sh.tako.compose.dependencies";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateOrder {
    StartFirst,
    StopFirst,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DependencyCondition {
    Started,
    Healthy,
    Completed,
}

// Do not derive Debug: the resolved model includes secret environment values.
pub(crate) struct ServicePlan {
    pub name: String,
    pub fingerprint: String,
    pub replicas: u32,
    pub configured_replicas: u32,
    pub stopped: bool,
    pub order: UpdateOrder,
    pub monitor: Duration,
    pub dependencies: BTreeMap<String, DependencyCondition>,
    pub completed: bool,
}

pub(crate) struct Plan {
    pub model: Value,
    pub services: Vec<ServicePlan>,
}

impl Plan {
    pub fn new(mut model: Value, runtime: &ComposeRuntime) -> Result<Self, String> {
        if runtime.sdk.is_none() && runtime.config.has_sdk_services() {
            return Err(
                "Compose sdk: true services need the group's Tako runtime, which is unavailable"
                    .into(),
            );
        }
        let definitions = model["services"]
            .as_object_mut()
            .ok_or("Compose has no services")?;
        let mut plans = BTreeMap::new();
        for (name, definition) in definitions.iter_mut() {
            validate_service(name, definition)?;
            // Compare stable prepared image identities. Runtime creation
            // pins the exact inspected image ID.
            definition.as_object_mut().unwrap().remove("pull_policy");
            definition["ports"] = json!([]);
            let replicas = definition
                .pointer("/deploy/replicas")
                .or_else(|| definition.get("scale"))
                .and_then(Value::as_u64)
                .unwrap_or(1);
            let replicas = runtime
                .replicas
                .get(name)
                .map(|n| u64::from(*n))
                .unwrap_or(replicas);
            if replicas > 128 || (runtime.is_ingress(name) && replicas == 0) {
                return Err(format!(
                    "Compose service '{name}': HTTP ingress supports 1..128 replicas; other services support 0..128 replicas"
                ));
            }
            let stopped = runtime.stopped || runtime.stopped_services.contains(name);
            let writable_volumes = definition["volumes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|v| v["type"] == "volume" && v["read_only"] != true)
                .filter_map(|v| v["source"].as_str().map(str::to_owned))
                .collect::<BTreeSet<_>>();
            let explicit = definition
                .pointer("/deploy/update_config/order")
                .and_then(Value::as_str);
            let order = match explicit {
                Some("start-first") => UpdateOrder::StartFirst,
                Some("stop-first") => UpdateOrder::StopFirst,
                None if runtime.is_ingress(name) && writable_volumes.is_empty() => {
                    UpdateOrder::StartFirst
                }
                None => UpdateOrder::StopFirst,
                Some(_) => {
                    return Err(format!(
                        "Compose service '{name}': update order must be start-first or stop-first"
                    ));
                }
            };
            let monitor = match definition.pointer("/deploy/update_config/monitor") {
                Some(value) => monitor_duration(value)?,
                None => Duration::from_secs(5),
            };
            let mut dependencies = BTreeMap::new();
            if let Some(deps) = definition["depends_on"].as_object() {
                for (dependency, options) in deps {
                    if options.get("required") == Some(&Value::Bool(false))
                        || options["restart"] == true
                    {
                        return Err(format!(
                            "Compose service '{name}': optional dependencies and depends_on.restart are not supported in production"
                        ));
                    }
                    let condition = match options["condition"].as_str().unwrap_or("service_started")
                    {
                        "service_started" => DependencyCondition::Started,
                        "service_healthy" => DependencyCondition::Healthy,
                        "service_completed_successfully" => DependencyCondition::Completed,
                        _ => {
                            return Err(format!(
                                "Compose service '{name}': unsupported dependency condition"
                            ));
                        }
                    };
                    dependencies.insert(dependency.clone(), condition);
                }
            }
            plans.insert(
                name.clone(),
                ServicePlan {
                    name: name.clone(),
                    fingerprint: String::new(),
                    replicas: if stopped { 0 } else { replicas as u32 },
                    configured_replicas: replicas as u32,
                    stopped,
                    order,
                    monitor,
                    dependencies,
                    completed: false,
                },
            );
        }
        let completed: BTreeSet<String> = plans
            .values()
            .flat_map(|p| p.dependencies.iter())
            .filter(|(_, c)| **c == DependencyCondition::Completed)
            .map(|(name, _)| name.clone())
            .collect();
        for name in completed {
            let plan = plans
                .get_mut(&name)
                .ok_or_else(|| format!("Unknown Compose dependency '{name}'"))?;
            if runtime.is_ingress(&name) {
                return Err("The HTTP ingress cannot be a completed dependency job".into());
            }
            plan.completed = true;
            plan.order = UpdateOrder::StopFirst;
        }
        if let Some(network) = &runtime.native_network {
            network.apply(&mut model)?;
        }
        // Fingerprint only what affects this service's containers, including the
        // referenced resources, never unrelated services.
        for plan in plans.values_mut() {
            let mut definition = model["services"][&plan.name].clone();
            let object = definition.as_object_mut().unwrap();
            for key in ["depends_on", "scale"] {
                object.remove(key);
            }
            if let Some(deploy) = object.get_mut("deploy").and_then(Value::as_object_mut) {
                deploy.remove("replicas");
                deploy.remove("update_config");
                if deploy.is_empty() {
                    object.remove("deploy");
                }
            }
            // Dependency conditions live in immutable container labels for
            // rollback. A changed graph therefore needs a new generation too.
            let mut identity = json!({"service": definition, "dependencies": plan.dependencies,"job":plan.completed});
            for kind in ["networks", "volumes", "configs", "secrets"] {
                let references = referenced_resources(&definition, kind);
                for reference in references {
                    let resource = &model[kind][&reference];
                    identity[kind][&reference] = resource.clone();
                    if let Some(key) = resource["environment"].as_str() {
                        let value = runtime.env.get(key).ok_or_else(|| {
                            format!("Compose resource environment '{key}' is not an app variable or secret")
                        })?;
                        identity[kind][&reference]["x-tako-environment-content"] =
                            json!(hex::encode(Sha256::digest(value.as_bytes())));
                    }
                }
            }
            // Route-only changes must not replace healthy containers.
            identity["service"]
                .as_object_mut()
                .unwrap()
                .remove("x-tako");
            identity["ingress_port"] = serde_json::to_value(runtime.ingress_ports.get(&plan.name))
                .map_err(|e| e.to_string())?;
            identity["managed_shared_data"] = runtime.shared_mount().unwrap_or(Value::Null);
            // Only SDK services carry the runtime, so plain services keep
            // their identity and are replaced only when they change.
            let bound = runtime.bound_for(&plan.name);
            if !bound.is_empty() {
                identity["bindings"] = json!(hex::encode(Sha256::digest(
                    serde_json::to_vec(&bound).expect("string map")
                )));
            }
            let sdk = runtime.sdk_identity(&plan.name);
            if !sdk.is_null() {
                identity["sdk"] = sdk;
            }
            plan.fingerprint = hex::encode(Sha256::digest(
                serde_json::to_vec(&identity).map_err(|e| e.to_string())?,
            ));
        }
        let mut ordered = Vec::new();
        let mut visiting = BTreeSet::new();
        let mut visited = BTreeSet::new();
        for name in plans.keys() {
            visit(name, &plans, &mut visiting, &mut visited, &mut ordered)?;
        }
        Ok(Self {
            model,
            services: ordered
                .into_iter()
                .map(|name| plans.remove(&name).unwrap())
                .collect(),
        })
    }

    pub fn container_model(
        &self,
        service: &ServicePlan,
        slot: u32,
        runtime: &ComposeRuntime,
    ) -> Result<Value, String> {
        let mut model = self.model.clone();
        let mut definition = model["services"][&service.name].clone();
        let object = definition.as_object_mut().unwrap();
        object.remove("depends_on");
        object.remove("scale");
        if let Some(deploy) = object.get_mut("deploy").and_then(Value::as_object_mut) {
            deploy.remove("update_config");
            deploy.insert("replicas".into(), json!(1));
        }
        if let Some(networks) = object.get_mut("networks").and_then(Value::as_object_mut) {
            for (name, options) in networks.iter_mut() {
                if crate::NativeNetwork::is_resource(name) {
                    continue;
                }
                if options.is_null() {
                    *options = json!({});
                }
                let mut aliases = options["aliases"].as_array().cloned().unwrap_or_default();
                if !aliases.contains(&json!(service.name)) {
                    aliases.push(json!(service.name));
                }
                options["aliases"] = json!(aliases);
            }
        }
        runtime.inject_shared_data(&mut definition);
        runtime.inject_tako(&service.name, &mut definition)?;
        definition["labels"][SERVICE_LABEL] = json!(service.name);
        if service.completed {
            definition["labels"][JOB_LABEL] = json!("true");
        }
        definition["labels"][SLOT_LABEL] = json!(slot.to_string());
        definition["labels"][FINGERPRINT_LABEL] = json!(service.fingerprint);
        definition["labels"][RELEASE_LABEL] = json!(runtime.directory);
        definition["labels"][DEPENDENCIES_LABEL] = json!(json!(service.dependencies).to_string());
        if let Some(port) = runtime.ingress_ports.get(&service.name) {
            // The runtime allocates the loopback port atomically; reuse it when adopting
            // this generation after a restart or an unchanged deployment.
            definition["ports"] =
                json!([{"host_ip":"127.0.0.1", "published":"0", "target":port, "protocol":"tcp"}]);
        }
        model["services"] = json!({ (service.generation(slot)): definition });
        Ok(model)
    }
}

impl ServicePlan {
    pub fn generation(&self, slot: u32) -> String {
        format!("{}-{slot}-{}", self.name, &self.fingerprint[..24])
    }
}

fn referenced_resources(service: &Value, kind: &str) -> BTreeSet<String> {
    if kind == "networks" {
        return service[kind]
            .as_object()
            .into_iter()
            .flat_map(|v| v.keys().cloned())
            .collect();
    }
    service[kind]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| kind != "volumes" || v["type"] == "volume")
        .filter_map(|v| v["source"].as_str().map(str::to_owned))
        .collect()
}

fn visit(
    name: &str,
    plans: &BTreeMap<String, ServicePlan>,
    visiting: &mut BTreeSet<String>,
    visited: &mut BTreeSet<String>,
    ordered: &mut Vec<String>,
) -> Result<(), String> {
    if visited.contains(name) {
        return Ok(());
    }
    if !visiting.insert(name.into()) {
        return Err(format!("Compose dependency cycle at '{name}'"));
    }
    let plan = plans
        .get(name)
        .ok_or_else(|| format!("Unknown Compose dependency '{name}'"))?;
    for dependency in plan.dependencies.keys() {
        let dependency_plan = plans
            .get(dependency)
            .ok_or_else(|| format!("Unknown Compose dependency '{dependency}'"))?;
        if dependency_plan.replicas == 0 && !dependency_plan.stopped && !plan.stopped {
            return Err(format!(
                "Required Compose dependency '{dependency}' has zero replicas"
            ));
        }
        visit(dependency, plans, visiting, visited, ordered)?;
    }
    visiting.remove(name);
    visited.insert(name.into());
    ordered.push(name.into());
    Ok(())
}

fn validate_service(name: &str, service: &Value) -> Result<(), String> {
    crate::validation::validate_service(name, service)?;
    for key in [
        "container_name",
        "network_mode",
        "profiles",
        "links",
        "external_links",
        "volumes_from",
        "develop",
        "post_start",
        "pre_stop",
    ] {
        if service.get(key).is_some() {
            return Err(format!(
                "Compose service '{name}': {key} is not supported by production service updates"
            ));
        }
    }
    for key in ["ipc", "pid"] {
        if service[key]
            .as_str()
            .is_some_and(|s| s.starts_with("service:"))
        {
            return Err(format!(
                "Compose service '{name}': shared service namespaces are not supported"
            ));
        }
    }
    if let Some(update) = service
        .pointer("/deploy/update_config")
        .and_then(Value::as_object)
    {
        for key in update.keys() {
            if !matches!(key.as_str(), "order" | "monitor") {
                return Err(format!(
                    "Compose service '{name}': update_config supports order and monitor only"
                ));
            }
        }
    }
    if service.pointer("/deploy/rollback_config").is_some() {
        return Err(format!(
            "Compose service '{name}': rollback_config is not supported; Tako restores the previous deployment on failure"
        ));
    }
    if service["labels"]
        .as_object()
        .is_some_and(|labels| labels.keys().any(|k| k.starts_with("sh.tako.compose.")))
    {
        return Err(format!(
            "Compose service '{name}': sh.tako.compose labels are reserved"
        ));
    }
    for v in service["volumes"].as_array().into_iter().flatten() {
        if v["type"] == "volume" && v["source"].as_str().is_none_or(str::is_empty) {
            return Err(format!(
                "Compose service '{name}': anonymous volumes cannot survive service replacement; declare a named volume"
            ));
        }
    }
    Ok(())
}

fn monitor_duration(value: &Value) -> Result<Duration, String> {
    let duration = parse_duration(value, "update_config.monitor")?;
    // Limit monitoring so a typo cannot hold the deployment lock indefinitely.
    if duration > Duration::from_secs(120) {
        return Err("update_config.monitor must be between 0s and 2m".into());
    }
    Ok(duration)
}

pub(crate) fn parse_duration(value: &Value, field: &str) -> Result<Duration, String> {
    let invalid = || format!("Invalid Compose {field} duration");
    let mut rest = value
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(invalid)?;
    if rest == "0" {
        return Ok(Duration::ZERO);
    }
    let mut seconds = 0.0f64;
    while !rest.is_empty() {
        let end = rest
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .ok_or_else(invalid)?;
        let count: f64 = rest[..end].parse().map_err(|_| invalid())?;
        rest = &rest[end..];
        let (unit, multiplier) = [
            ("ms", 0.001),
            ("us", 0.000001),
            ("µs", 0.000001),
            ("ns", 0.000000001),
            ("h", 3600.0),
            ("m", 60.0),
            ("s", 1.0),
        ]
        .into_iter()
        .find(|(unit, _)| rest.starts_with(unit))
        .ok_or_else(invalid)?;
        seconds += count * multiplier;
        rest = &rest[unit.len()..];
    }
    Duration::try_from_secs_f64(seconds).map_err(|_| invalid())
}

#[cfg(test)]
mod tests;
