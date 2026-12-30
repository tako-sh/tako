//! Explicit Platform deployments use the approved local identity. Placement
//! supplies device IDs only. The verified network inventory supplies addresses.
use super::{Console, Result, post};
use crate::config::{LocalNetwork, ServerInventory};
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

type Images = BTreeMap<String, String>;

#[derive(Deserialize, Debug, PartialEq, Eq)]
struct Response {
    repository: String,
    servers: Vec<String>,
    version: Option<String>,
    #[serde(rename = "artifactVersions", default)]
    artifact_versions: Vec<String>,
    #[serde(default)]
    images: Images,
}

pub(crate) struct Placement {
    pub(crate) repository: String,
    pub(crate) images: Images,
    pub(crate) artifact_versions: Vec<String>,
    version: Option<String>,
    servers: BTreeSet<String>,
    network: LocalNetwork,
    scope: String,
}

async fn request(
    mut body: serde_json::Value,
    network: &LocalNetwork,
    scope: &str,
) -> Result<Response> {
    let console = Console::new()?;
    let session = console
        .load()?
        .filter(|s| s.platform.is_some())
        .ok_or("Sign in with tako auth login --workspace <slug> before using --platform.")?;
    body["network"] = json!(network.id);
    body["device"] = json!(network.device);
    body["scope"] = json!(scope);
    post(&console, &session, body).await
}

pub(crate) async fn placement(
    network: &LocalNetwork,
    project: &str,
    env: &str,
    version: Option<&str>,
) -> Result<Placement> {
    let scope = tako_core::project_deployment_id(project, env);
    let mut body = json!({"type": "artifactPlacement"});
    if let Some(version) = version {
        body["version"] = json!(version);
    }
    let response = request(body, network, &scope).await?;
    response.validate(network, scope, version)
}

impl Response {
    fn validate(
        self,
        network: &LocalNetwork,
        scope: String,
        version: Option<&str>,
    ) -> Result<Placement> {
        let servers: BTreeSet<_> = self.servers.iter().cloned().collect();
        if servers.is_empty() || servers.len() != self.servers.len() {
            return Err("Platform must assign one or more distinct network servers.".into());
        }
        if self.version.as_deref() != version || self.images.is_empty() != version.is_none() {
            return Err("Platform returned a different artifact version.".into());
        }
        if self.artifact_versions.len() > tako_core::RELEASE_HISTORY_LIMIT
            || self.artifact_versions.iter().any(|v| {
                v.is_empty()
                    || v.len() > 128
                    || !v
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
        {
            return Err("Platform returned an invalid list of artifact versions.".into());
        }
        for (service, image) in &self.images {
            let name = image.split_once('@').map(|(name, _)| name);
            let single = self.images.len() == 1
                && service == "app"
                && name == Some(self.repository.as_str());
            if (!single && name != Some(format!("{}-{service}", self.repository).as_str()))
                || tako_core::ReleaseArtifact::registry(image).is_none()
            {
                return Err("Platform returned an image outside its assigned repository or without a digest.".into());
            }
        }
        Ok(Placement {
            servers,
            network: network.clone(),
            scope,
            repository: self.repository,
            images: self.images,
            version: self.version,
            artifact_versions: self.artifact_versions,
        })
    }
}

impl Placement {
    pub(crate) fn targets(&self, inventory: &ServerInventory) -> Result<Vec<String>> {
        let mut missing = self.servers.clone();
        let mut names = Vec::new();
        for (name, entry) in &inventory.servers {
            if let Some(peer) = &entry.native
                && peer.network.id == self.network.id
                && self.servers.contains(&peer.server_id.to_string())
            {
                if !missing.remove(&peer.server_id.to_string()) {
                    return Err("Platform assignment matches multiple local servers.".into());
                }
                names.push(name.clone());
            }
        }
        if !missing.is_empty() {
            return Err("A planned Platform server is missing from this network. Sync the network and check the environment's placement.".into());
        }
        names.sort();
        Ok(names)
    }

    /// Reusing a build with different launch settings can produce a new release ID.
    pub(crate) fn artifact_version<'a>(&'a self, release: &'a str) -> &'a str {
        self.version.as_deref().unwrap_or(release)
    }

    pub(crate) async fn confirm_deploy(&self, release: &str, published: &Images) -> Result<()> {
        let version = self.artifact_version(release);
        let (body, images) = if self.version.is_some() {
            (
                json!({"type": "artifactPlacement", "version": version}),
                &self.images,
            )
        } else {
            (
                json!({"type": "publishArtifact", "version": version, "images": published}),
                published,
            )
        };
        let reply = request(body, &self.network, &self.scope).await?;
        self.confirm(reply, version, images)
    }

    fn confirm(&self, reply: Response, version: &str, images: &Images) -> Result<()> {
        let published = reply.validate(&self.network, self.scope.clone(), Some(version))?;
        if published.servers != self.servers
            || published.repository != self.repository
            || &published.images != images
        {
            return Err(format!("Platform placement or images changed while preparing {version}. No server was updated. Review the plan before deploying again.").into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::management_http::NativeTarget;
    const REPO: &str = "registry.example/team/shop/production/release";
    fn network() -> LocalNetwork {
        LocalNetwork {
            alias: "east".into(),
            name: "team".into(),
            id: "a".repeat(32),
            device: "f".repeat(64),
        }
    }

    fn plan() -> Response {
        Response {
            repository: REPO.into(),
            servers: vec!["a".repeat(64)],
            version: Some("v1".into()),
            artifact_versions: Vec::new(),
            images: [("app".into(), format!("{REPO}@sha256:{}", "c".repeat(64)))].into(),
        }
    }

    #[test]
    fn assignment_requires_every_device_in_the_matching_network() {
        let network = network();
        let plan = plan()
            .validate(&network, "shop/production".into(), Some("v1"))
            .unwrap();
        let mut inventory = ServerInventory::default();
        assert!(plan.targets(&inventory).is_err());
        let mut peer = NativeTarget {
            network: network.clone(),
            server_id: "a".repeat(64).parse().unwrap(),
            server_name: "edge".parse().unwrap(),
        };
        peer.network.id = "b".repeat(32);
        inventory.servers.entry("edge".into()).or_default().native = Some(peer.clone());
        assert!(plan.targets(&inventory).is_err());
        peer.network = network;
        inventory
            .servers
            .entry("east/edge".into())
            .or_default()
            .native = Some(peer);
        assert_eq!(plan.targets(&inventory).unwrap(), ["east/edge"]);
    }

    #[test]
    fn publication_and_release_ids_remain_distinct_after_promotion() {
        let response: Response = serde_json::from_value(json!({
            "repository": REPO, "servers": ["a".repeat(64)], "artifactVersions": ["v1", "v0"],
        }))
        .unwrap();
        let initial = response
            .validate(&network(), "shop/production".into(), None)
            .unwrap();
        assert_eq!(initial.artifact_versions, ["v1", "v0"]);
        assert_eq!(initial.artifact_version("v2"), "v2");
        let reused = plan()
            .validate(&network(), "shop/production".into(), Some("v1"))
            .unwrap();
        assert_eq!(reused.artifact_version("v2"), "v1");
    }

    #[test]
    fn publication_must_confirm_the_planned_devices_and_exact_pins() {
        let mut initial = plan();
        let images = std::mem::take(&mut initial.images);
        initial.version = None;
        let placement = initial
            .validate(&network(), "shop/production".into(), None)
            .unwrap();
        placement.confirm(plan(), "v1", &images).unwrap();
        let mut moved = plan();
        moved.servers[0] = "b".repeat(64);
        assert!(placement.confirm(moved, "v1", &images).is_err());
        let mut changed = plan();
        changed
            .images
            .insert("app".into(), format!("{REPO}@sha256:{}", "e".repeat(64)));
        assert!(placement.confirm(changed, "v1", &images).is_err());
    }

    #[test]
    fn reuse_requires_the_requested_version_and_scoped_immutable_images() {
        let check = |v: Response| v.validate(&network(), "shop/production".into(), Some("v1"));
        for image in [
            format!("{REPO}:latest"),
            format!("other.example/app@sha256:{}", "b".repeat(64)),
        ] {
            let mut p = plan();
            p.images.insert("app".into(), image);
            assert!(check(p).is_err());
        }
        let mut p = plan();
        p.servers.clear();
        assert!(check(p).is_err());
        assert!(
            plan()
                .validate(&network(), "shop/production".into(), Some("v2"))
                .is_err()
        );
        let mut p = plan();
        p.images = [(
            "web".into(),
            format!("{REPO}-web@sha256:{}", "a".repeat(64)),
        )]
        .into();
        check(p).unwrap();
    }
}
