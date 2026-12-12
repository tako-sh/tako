//! Promotion from CI supplies immutable images. These substitutions are
//! scoped to this invocation and never edit the project's configuration.
use crate::config::TakoToml;
use std::collections::BTreeMap;

#[derive(clap::Args, Debug, Default)]
pub(crate) struct ImageOverrides {
    /// Deploy a registry image by digest without a local build
    #[arg(long, value_name="NAME@sha256:DIGEST", value_parser=digest_image, conflicts_with="service_images")]
    image: Option<String>,

    /// Replace a Compose service's image or build (repeat per service)
    #[arg(long="service-image", value_name="SERVICE=NAME@sha256:DIGEST", value_parser=service_image)]
    service_images: Vec<(String, String)>,
}

fn digest_image(value: &str) -> Result<String, String> {
    let image = tako_core::container::validate_registry_image(value)?;
    let error = "Expected a registry image pinned by digest, e.g. ghcr.io/org/app@sha256:<64 lowercase hex characters>";
    let (name, digest) = image.split_once("@sha256:").ok_or(error)?;
    if name.is_empty()
        || name.ends_with(['/', ':'])
        || name.contains("//")
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_:/".contains(&b))
        || digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(error.into());
    }
    Ok(image.to_owned())
}

fn service_image(value: &str) -> Result<(String, String), String> {
    let (service, image) = value
        .split_once('=')
        .ok_or("Use SERVICE=NAME@sha256:DIGEST")?;
    if service.is_empty()
        || !service
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err("Invalid Compose service name".into());
    }
    Ok((service.to_owned(), digest_image(image)?))
}

impl ImageOverrides {
    pub(super) fn apply(self, config: &mut TakoToml) -> Result<BTreeMap<String, String>, String> {
        if let Some(image) = self.image {
            if config.compose.is_some() {
                return Err("Use --service-image with a Compose deployment".into());
            }
            config.image = Some(image);
            config.container = None;
            config.build = Default::default();
            config.build_stages.clear();
            config.main = None;
            config.start.clear();
        }
        if !self.service_images.is_empty() && config.compose.is_none() {
            return Err("--service-image requires a Compose deployment".into());
        }
        let mut overrides = BTreeMap::new();
        for (name, image) in self.service_images {
            if overrides.insert(name.clone(), image).is_some() {
                return Err(format!("--service-image supplied twice for '{name}'"));
            }
        }
        Ok(overrides)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_immutable_digest_and_named_service() {
        let digest = "a".repeat(64);
        let good = format!("localhost:5000/team/app@sha256:{digest}");
        assert_eq!(digest_image(&good).unwrap(), good);
        assert!(service_image(&format!("web={good}")).is_ok());
        assert!(service_image(&format!("={good}")).is_err());
        for invalid in [
            "app:latest",
            "image@sha256:12",
            "@sha256:",
            &format!("a@b@sha256:{digest}"),
            &format!("a@sha256:{digest}f"),
        ] {
            assert!(digest_image(invalid).is_err());
        }
    }

    #[test]
    fn promotion_replaces_build_only() {
        let mut config =
            TakoToml::parse("runtime='rust'\nmain='web'\n[container_options]\nport=8080").unwrap();
        let image = format!("registry.io/app@sha256:{}", "a".repeat(64));
        ImageOverrides {
            image: Some(image.clone()),
            ..Default::default()
        }
        .apply(&mut config)
        .unwrap();
        assert_eq!(config.image, Some(image));
        assert!(config.main.is_none());
        assert_eq!(config.container_options.port, 8080);
    }

    #[test]
    fn rejects_incompatible_modes_and_duplicate_overrides() {
        let mut config = TakoToml::default();
        let overrides = || ImageOverrides {
            image: None,
            service_images: vec![("web".into(), "one".into()), ("web".into(), "two".into())],
        };
        assert!(
            overrides()
                .apply(&mut config)
                .unwrap_err()
                .contains("requires")
        );
        config.compose = Some(tako_core::compose::ComposeConfig {
            file: "compose.yaml".into(),
            ..Default::default()
        });
        assert!(
            overrides()
                .apply(&mut config)
                .unwrap_err()
                .contains("twice")
        );
        assert!(
            ImageOverrides {
                image: Some("image".into()),
                ..Default::default()
            }
            .apply(&mut config)
            .is_err()
        );
    }
}
