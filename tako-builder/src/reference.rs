use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{BuildError, Result};

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ImageRef {
    /// Canonical registry host, e.g. `docker.io` or `ghcr.io`.
    pub registry: String,
    pub repository: String,
    pub tag: Option<String>,
    pub digest: Option<String>,
}

impl ImageRef {
    pub fn parse(raw: &str) -> Result<Self> {
        let raw = raw.trim();
        if raw.is_empty() || raw.len() > 1024 || raw.starts_with(['-', '.', '/']) {
            return Err(BuildError::new(format!("invalid image reference '{raw}'")));
        }
        if raw.contains("://")
            || raw
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return Err(BuildError::new(format!("invalid image reference '{raw}'")));
        }
        let (name_part, digest) = match raw.split_once('@') {
            Some((name, digest)) => {
                let hex = digest.strip_prefix("sha256:").unwrap_or_default();
                if hex.len() != 64
                    || !hex
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                {
                    return Err(BuildError::new(format!("invalid image digest in '{raw}'")));
                }
                (name, Some(format!("sha256:{hex}")))
            }
            None => (raw, None),
        };
        let parts: Vec<&str> = name_part.split('/').collect();
        if parts.iter().any(|p| p.is_empty()) {
            return Err(BuildError::new(format!("invalid image reference '{raw}'")));
        }
        let mut start = 0;
        let mut registry = "docker.io".to_string();
        if parts.len() > 1 {
            let first = parts[0];
            if first == "localhost"
                || first.contains('.')
                || first.contains(':')
                || first != first.to_ascii_lowercase()
            {
                if first == "index.docker.io" {
                    registry = "docker.io".into();
                } else {
                    validate_registry(first, raw)?;
                    registry = first.to_string();
                }
                start = 1;
            }
        }
        let last = name_part.rsplit('/').next().unwrap_or(name_part);
        let (leaf, tag) = if digest.is_some() {
            // A digest reference may also carry a tag; keep both unless no colon.
            match last.rsplit_once(':') {
                Some((leaf, tag)) => (leaf, Some(tag.to_string())),
                None => (last, None),
            }
        } else {
            match last.rsplit_once(':') {
                Some((leaf, tag)) => (leaf, Some(tag.to_string())),
                None => (last, Some("latest".to_string())),
            }
        };
        if let Some(tag) = &tag {
            validate_tag(tag, raw)?;
        }
        if leaf.is_empty() || !valid_repository_component(leaf) {
            return Err(BuildError::new(format!(
                "invalid image repository in '{raw}'"
            )));
        }
        let mut repo_parts = Vec::new();
        if registry == "docker.io" && start == parts.len() - 1 {
            repo_parts.push("library".to_string());
        }
        for i in start..parts.len() - 1 {
            if !valid_repository_component(parts[i]) {
                return Err(BuildError::new(format!(
                    "invalid image repository in '{raw}'"
                )));
            }
            repo_parts.push(parts[i].to_string());
        }
        repo_parts.push(leaf.to_string());
        let repository = repo_parts.join("/");
        let result = Self {
            registry,
            repository,
            tag,
            digest,
        };
        if result.canonical_name().len() > 512 {
            return Err(BuildError::new("image reference is too long"));
        }
        Ok(result)
    }

    pub fn canonical_name(&self) -> String {
        let mut name = format!("{}/{}", self.registry, self.repository);
        if let Some(tag) = &self.tag {
            name.push(':');
            name.push_str(tag);
        }
        if let Some(digest) = &self.digest {
            name.push('@');
            name.push_str(digest);
        }
        name
    }

    /// The reference used to request a manifest or blob from a registry.
    pub fn reference(&self) -> String {
        if let Some(digest) = &self.digest {
            digest.clone()
        } else if let Some(tag) = &self.tag {
            tag.clone()
        } else {
            "latest".into()
        }
    }

    pub fn api_endpoint(&self) -> &str {
        if self.registry == "docker.io" {
            "registry-1.docker.io"
        } else {
            &self.registry
        }
    }
}

impl fmt::Display for ImageRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical_name())
    }
}

fn valid_repository_component(part: &str) -> bool {
    if part.is_empty()
        || part.len() > 255
        || part.starts_with(['.', '_', '-'])
        || part.ends_with(['.', '-'])
    {
        return false;
    }
    part.bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}

fn validate_tag(tag: &str, raw: &str) -> Result<()> {
    if tag.is_empty()
        || tag.len() > 128
        || tag.starts_with(['.', '-'])
        || !tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        return Err(BuildError::new(format!("invalid image tag in '{raw}'")));
    }
    Ok(())
}

fn validate_registry(host: &str, raw: &str) -> Result<()> {
    let (hostname, port) = match host.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => (host, Some(port)),
        _ => (host, None),
    };
    if let Some(port) = port
        && (port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(BuildError::new(format!("invalid registry in '{raw}'")));
    }
    if hostname.is_empty()
        || !hostname
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
        || hostname
            .split('.')
            .any(|label| label.is_empty() || label.starts_with('-') || label.ends_with('-'))
    {
        return Err(BuildError::new(format!("invalid registry in '{raw}'")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_docker_hub_and_parses_ports_digests() {
        let alpine = ImageRef::parse("alpine:3.22").unwrap();
        assert_eq!(alpine.registry, "docker.io");
        assert_eq!(alpine.repository, "library/alpine");
        assert_eq!(alpine.tag.as_deref(), Some("3.22"));
        assert_eq!(alpine.canonical_name(), "docker.io/library/alpine:3.22");

        let ghcr = ImageRef::parse("ghcr.io/org/app").unwrap();
        assert_eq!(ghcr.registry, "ghcr.io");
        assert_eq!(ghcr.repository, "org/app");
        assert_eq!(ghcr.tag.as_deref(), Some("latest"));

        let local = ImageRef::parse("localhost:5000/team/app:ci").unwrap();
        assert_eq!(local.registry, "localhost:5000");
        assert_eq!(local.repository, "team/app");
        assert_eq!(local.reference(), "ci");

        let digest = format!("sha256:{}", "a".repeat(64));
        let pinned = ImageRef::parse(&format!("debian:bookworm-slim@{digest}")).unwrap();
        assert_eq!(pinned.digest.as_deref(), Some(digest.as_str()));
        assert_eq!(pinned.reference(), digest);
    }

    #[test]
    fn rejects_invalid_references() {
        for raw in [
            "",
            "https://x/y",
            "UPPER/repo:tag",
            "app:",
            "app@sha256:abc",
            "-app:latest",
        ] {
            assert!(ImageRef::parse(raw).is_err(), "{raw}");
        }
    }
}
