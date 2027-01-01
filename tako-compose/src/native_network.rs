use serde_json::{Value, json};
use std::{net::Ipv4Addr, path::Path, time::Duration};

use crate::engine_output;

const RESOURCE: &str = "tako_native_services";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeNetwork {
    network_id: String,
    name: String,
    bridge: String,
    gateway: Ipv4Addr,
}

impl NativeNetwork {
    /// Only the local runtime consumes this bridge key. Mesh signatures
    /// always use the original network identity and the environment name.
    pub fn for_slot(network_id: &str, slot: u8) -> Result<Self, String> {
        roka_oci::network::native_gateway(network_id)?;
        if !(1..=254).contains(&slot) {
            return Err("invalid subnet slot".into());
        }
        let mut key = network_id.to_owned();
        key.replace_range(10..12, &format!("{slot:02x}"));
        key.replace_range(14..16, &format!("{slot:02x}"));
        Self::new(&key)
    }

    pub fn new(network_id: &str) -> Result<Self, String> {
        let gateway = roka_oci::network::native_gateway(network_id)?;
        Ok(Self {
            network_id: network_id.into(),
            name: format!("tako-svc-{}", &network_id[..12]),
            bridge: roka_oci::network::native_bridge_name(network_id)?,
            gateway,
        })
    }

    pub fn network_id(&self) -> &str {
        &self.network_id
    }
    pub(crate) fn attachment(&self) -> roka_oci::service::Network {
        roka_oci::service::Network::native(self.name.clone(), self.network_id.clone())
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

    fn relay_command(&self) -> std::io::Result<tokio::process::Command> {
        let pid = std::fs::read_to_string(roka_oci::run_dir().join("owner.pid"))?
            .trim()
            .parse::<u32>()
            .map_err(std::io::Error::other)?;
        if pid <= 1 {
            return Err(std::io::Error::other("Invalid network owner PID"));
        }
        let namespaces = roka_oci::namespaces::NamespaceSet::relay(pid)?;
        let mut command = tokio::process::Command::new("/usr/local/bin/tako-runtime");
        command.env_clear().kill_on_drop(true).process_group(0).env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/sbin:/usr/bin:/sbin:/bin".into()),
        );
        roka_oci::namespaces::attach(command.as_std_mut(), namespaces);
        command.args(["runtime-relay", self.network_id()]);
        Ok(command)
    }

    /// The independent runtime owns this namespace. The relay
    /// watches its parent pipe, including when the server exits abruptly.
    pub async fn run_relay(&self, directory: &Path) -> std::io::Result<std::process::ExitStatus> {
        let mut child = self
            .relay_command()?
            .arg(directory)
            .arg(std::fs::read_link("/proc/self/ns/net")?)
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        let _keepalive = child.stdin.take();
        child.wait().await
    }

    pub(crate) async fn ensure_bridge(&self) -> Result<(), String> {
        // The runtime verifies this abstract socket again in the owner
        // namespace before allowing a task onto the shared service bridge.
        let mut check = self.relay_command().map_err(|e| e.to_string())?;
        check.arg("--check");
        engine_output(check, Duration::from_secs(15))
            .await
            .map_err(|e| format!("Private service relay unavailable: {e}"))?;
        Ok(())
    }

    pub(crate) fn app_network(&self, data_path: &str) -> String {
        // Use the same service-owned app/environment data root for HTTP
        // replicas, hooks and workers. No app path is passed to the engine.
        let scope = crate::digest(&format!("{}:{data_path}", self.network_id));
        format!("tako-app-{scope}")
    }

    pub async fn ensure_standalone(&self, _data_path: &str) -> Result<(), String> {
        self.ensure_bridge().await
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
    fn every_network_selector_uses_the_reserved_service_subnet_pool() {
        let mut subnets = std::collections::BTreeSet::new();
        for selector in 0..=u8::MAX {
            let id = format!("001122334455{selector:02x}b38899aabbccddeeff");
            let network = NativeNetwork::new(&id).unwrap();
            let [first, second, third, host] = network.gateway().octets();
            assert_eq!((first, third, host), (10, 179, 1));
            assert!((56..88).contains(&second), "{}", network.subnet());
            subnets.insert(network.subnet());
        }
        assert_eq!(subnets.len(), 32);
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
