use serde_json::{Value, json};
use std::{net::Ipv4Addr, path::Path, time::Duration};

use crate::{engine_command, engine_output};

const RESOURCE: &str = "tako_native_services";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeNetwork {
    network_id: String,
    name: String,
    bridge: String,
    gateway: Ipv4Addr,
}

impl NativeNetwork {
    pub fn new(network_id: &str) -> Result<Self, String> {
        if network_id.len() != 32
            || !network_id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("native network ID must be 32 lowercase hex characters".into());
        }
        let bytes = hex::decode(network_id).map_err(|e| e.to_string())?;
        // Stay clear of Podman's default and automatic bridge subnets.
        Ok(Self {
            network_id: network_id.into(),
            name: format!("tako-svc-{}", &network_id[..12]),
            bridge: format!("tks{}", &network_id[..12]),
            gateway: Ipv4Addr::new(10, 64 + bytes[6] % 32, bytes[7], 1),
        })
    }

    pub fn network_id(&self) -> &str {
        &self.network_id
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn bridge(&self) -> &str {
        &self.bridge
    }
    pub fn gateway(&self) -> Ipv4Addr {
        self.gateway
    }
    pub fn subnet(&self) -> String {
        let [a, b, c, _] = self.gateway.octets();
        format!("{a}.{b}.{c}.0/24")
    }

    fn relay_command(&self) -> tokio::process::Command {
        let mut command = engine_command(false);
        command.args([
            "unshare",
            "--rootless-netns",
            "/usr/bin/python3",
            "-I",
            "-c",
            include_str!("native_relay.py"),
            self.network_id(),
            self.bridge(),
            &self.subnet(),
            &self.gateway().to_string(),
        ]);
        command
    }

    /// Keep the namespace alive while the primary server runs. The relay
    /// watches its parent pipe, including when the server exits abruptly.
    pub async fn run_relay(&self, directory: &Path) -> std::io::Result<std::process::ExitStatus> {
        let mut child = self
            .relay_command()
            .arg(directory)
            .arg(std::fs::read_link("/proc/self/ns/net")?)
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        let _keepalive = child.stdin.take();
        child.wait().await
    }

    fn verify_bridge(&self, network: &Value) -> Result<(), String> {
        if network["name"] != self.name
            || network["driver"] != "bridge"
            || network["network_interface"] != self.bridge
            || network["labels"]["sh.tako.network"] != self.network_id
            || network["internal"] != true
            || network["dns_enabled"] != false
            || network["ipv6_enabled"] != false
            || network["subnets"].as_array().map(Vec::len) != Some(1)
            || network["subnets"][0]["subnet"] != self.subnet()
            || network["subnets"][0]["gateway"] != self.gateway.to_string()
        {
            return Err(format!(
                "Conflicting Podman network {} (expected managed internal bridge {})",
                self.name,
                self.subnet()
            ));
        }
        Ok(())
    }

    pub(crate) async fn ensure_bridge(&self) -> Result<(), String> {
        // Never attach a service unless the relay has installed isolation
        // rules in this exact rootless network namespace.
        let mut check = self.relay_command();
        check.arg("--check");
        engine_output(check, Duration::from_secs(15))
            .await
            .map_err(|e| format!("Private Podman relay unavailable: {e}"))?;
        let mut create = engine_command(false);
        create.args([
            "network",
            "create",
            "--ignore",
            "--internal",
            "--disable-dns",
            "--driver",
            "bridge",
            "--interface-name",
            self.bridge(),
            "--label",
            &format!("sh.tako.network={}", self.network_id()),
            "--gateway",
            &self.gateway.to_string(),
            "--subnet",
            &self.subnet(),
            self.name(),
        ]);
        engine_output(create, Duration::from_secs(60)).await?;
        // --ignore handles concurrent deploys, but does not verify ownership.
        self.verify_bridge(&Self::inspect(self.name()).await?)
    }

    async fn inspect(name: &str) -> Result<Value, String> {
        let mut inspect = engine_command(false);
        inspect.args(["network", "inspect", name]);
        let output = engine_output(inspect, Duration::from_secs(30)).await?;
        let networks: Vec<Value> =
            serde_json::from_slice(&output).map_err(|_| "Invalid Podman network inspection")?;
        networks
            .into_iter()
            .next()
            .ok_or_else(|| "Missing Podman network".into())
    }

    fn app_network(&self, data_path: &str) -> String {
        // Use the same service-owned app/environment data root for HTTP
        // replicas, hooks and workers. No app path is passed to the engine.
        let scope = crate::digest(&format!("{}:{data_path}", self.network_id));
        format!("tako-app-{scope}")
    }

    /// Standalone applications also need a routable network. Never put
    /// unrelated deployments on a shared default bridge.
    pub async fn ensure_standalone(&self, data_path: &str) -> Result<(), String> {
        self.ensure_bridge().await?;
        let name = self.app_network(data_path);
        let mut create = engine_command(false);
        create.args([
            "network",
            "create",
            "--ignore",
            "--disable-dns",
            "--opt=isolate=true",
            "--driver",
            "bridge",
            "--label",
            &format!("sh.tako.network={}", self.network_id()),
            "--label",
            &format!("sh.tako.app-network={name}"),
            &name,
        ]);
        engine_output(create, Duration::from_secs(60)).await?;
        let network = Self::inspect(&name).await?;
        if network["name"] != name
            || network["driver"] != "bridge"
            || network["labels"]["sh.tako.network"] != self.network_id
            || network["labels"]["sh.tako.app-network"] != name
            || network["internal"] != false
            || network["dns_enabled"] != false
            || !matches!(network["options"]["isolate"].as_str(), Some("true" | "1"))
        {
            return Err(format!("Conflicting Podman application network {name}"));
        }
        Ok(())
    }

    pub fn standalone_args(&self, data_path: &str) -> [String; 3] {
        [
            format!("--network={}", self.app_network(data_path)),
            format!("--network={}", self.name()),
            format!("--dns={}", self.gateway()),
        ]
    }

    pub(crate) fn is_resource(name: &str) -> bool {
        name == RESOURCE
    }

    pub(crate) fn apply(&self, model: &mut Value) -> Result<(), String> {
        if model
            .get("networks")
            .and_then(|v| v.get(RESOURCE))
            .is_some()
        {
            return Err("Compose network name tako_native_services is reserved".into());
        }
        let services = model["services"]
            .as_object_mut()
            .ok_or("Compose has no services")?;
        let mut needs_default = false;
        for service in services.values_mut() {
            let definition = service.as_object_mut().ok_or("invalid Compose service")?;
            let networks = definition.entry("networks").or_insert_with(|| {
                needs_default = true;
                json!({"default": {}})
            });
            let networks = networks
                .as_object_mut()
                .ok_or("expected resolved Compose networks")?;
            if networks.contains_key(RESOURCE) {
                return Err("Compose service references reserved native network".into());
            }
            networks.insert(RESOURCE.into(), json!({}));
            definition.insert("dns".into(), json!([self.gateway.to_string()]));
        }
        if model.get("networks").is_none() {
            model["networks"] = json!({});
        }
        let networks = model["networks"]
            .as_object_mut()
            .ok_or("invalid Compose networks")?;
        if needs_default {
            networks.entry("default").or_insert_with(|| json!({}));
        }
        networks.insert(RESOURCE.into(), json!({"external":true,"name":self.name}));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_identity_is_deterministic_and_cannot_come_from_app_input() {
        let network = NativeNetwork::new("00112233445566778899aabbccddeeff").unwrap();
        assert_eq!(network.name(), "tako-svc-001122334455");
        assert_eq!(network.bridge(), "tks001122334455");
        assert_eq!(network.gateway().to_string(), "10.70.119.1");
        assert_eq!(network.subnet(), "10.70.119.0/24");
        assert!(NativeNetwork::new("../../evil").is_err());
        assert!(NativeNetwork::new("00112233445566778899AABBCCDDEEFF").is_err());
    }

    #[test]
    fn bridge_must_be_owned_internal_and_use_the_exact_managed_subnet() {
        let network = NativeNetwork::new("00112233445566778899aabbccddeeff").unwrap();
        let actual = json!({
            "name":network.name(), "driver":"bridge", "network_interface":network.bridge(),
            "labels":{"sh.tako.network":network.network_id()}, "internal":true,
            "dns_enabled":false,"ipv6_enabled":false,
            "subnets":[{"subnet":network.subnet(),"gateway":network.gateway()}]
        });
        network.verify_bridge(&actual).unwrap();
        for key in actual.as_object().unwrap().keys() {
            let mut changed = actual.clone();
            changed[key] = Value::Null;
            assert!(network.verify_bridge(&changed).is_err(), "{key}");
        }
    }

    #[test]
    fn standalone_egress_is_scoped_to_the_deployment_and_dns_uses_the_relay() {
        let network = NativeNetwork::new("00112233445566778899aabbccddeeff").unwrap();
        let web = network.standalone_args("/opt/tako/apps/shop/prod/data/app");
        let staging = network.standalone_args("/opt/tako/apps/shop/staging/data/app");
        assert_ne!(web[0], staging[0]);
        assert!(!web[0].contains("shop"));
        assert_eq!(web[1..], staging[1..]);
        assert_eq!(web[1], "--network=tako-svc-001122334455");
        assert_eq!(web[2], "--dns=10.70.119.1");
    }

    #[test]
    fn managed_dns_and_network_preserve_stack_networks_and_application_environment() {
        let network = NativeNetwork::new("00112233445566778899aabbccddeeff").unwrap();
        let mut model = json!({
            "services": {
                "web": {"networks":{"frontend":{"aliases":["api"]}},"dns":["8.8.8.8"],"environment":{"PORT":"8080"}},
                "redis": {"image":"redis"}
            },
            "networks":{"frontend":{"internal":true}}
        });
        network.apply(&mut model).unwrap();
        assert_eq!(
            model["services"]["web"]["networks"]["frontend"],
            json!({"aliases":["api"]})
        );
        assert_eq!(
            model["services"]["web"]["environment"],
            json!({"PORT":"8080"})
        );
        assert_eq!(
            model["services"]["redis"]["networks"],
            json!({"default":{},RESOURCE:{}})
        );
        assert_eq!(model["services"]["web"]["dns"], json!(["10.70.119.1"]));
        assert_eq!(
            model["networks"][RESOURCE],
            json!({"external":true,"name":network.name()})
        );
        assert_eq!(model["networks"]["frontend"], json!({"internal":true}));
        assert!(network.apply(&mut model).is_err());
    }
}
