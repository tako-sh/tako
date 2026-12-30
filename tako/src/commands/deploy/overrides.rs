//! Promotion from CI supplies immutable images. These substitutions are
//! scoped to this invocation and never edit the project's configuration.
use crate::config::TakoToml;
use std::collections::BTreeMap;

#[derive(clap::Args, Debug, Default)]
pub(crate) struct ImageOverrides {
    /// Publish once to this repository and deploy the immutable digest
    #[arg(long, value_name="REGISTRY/REPOSITORY", value_parser=repository, conflicts_with_all=["image","service_images"])]
    pub(super) registry: Option<String>,

    /// Use the repository and target servers assigned by Tako Platform
    #[arg(long, conflicts_with_all=["registry","image","service_images"])]
    pub(super) platform: bool,

    /// Deploy a previously published Platform version without rebuilding
    #[arg(long, value_name="VERSION", requires="platform", value_parser=clap::builder::NonEmptyStringValueParser::new())]
    pub(super) artifact: Option<String>,

    /// Deploy a registry image by digest without a local build
    #[arg(long, value_name="NAME@sha256:DIGEST", value_parser=digest_image, conflicts_with="service_images")]
    image: Option<String>,

    /// Replace a Compose service's image or build (repeat per service)
    #[arg(long="service-image", value_name="SERVICE=NAME@sha256:DIGEST", value_parser=service_image)]
    service_images: Vec<(String, String)>,
}

#[derive(Default, Debug)]
pub(super) struct DeployImages {
    pub registry: Option<String>,
    pub services: BTreeMap<String, String>,
    pub require_published: bool,
}

fn repository(value: &str) -> Result<String, String> {
    let error = "Use a repository without a tag or digest, e.g. ghcr.io/org/app";
    let (host, path) = value.split_once('/').ok_or(error)?;
    // Unqualified names such as team/app would silently target Docker Hub.
    if value.len() > 255
        || value.trim() != value
        || path.contains([':', '@'])
        || host
            .rsplit_once(':')
            .is_some_and(|(_, port)| !matches!(port.parse::<u16>(), Ok(1..)))
        || !tako_builder::ImageRef::parse(value).is_ok_and(|image| image.registry == host)
    {
        return Err(error.into());
    }
    Ok(value.into())
}

fn digest_image(value: &str) -> Result<String, String> {
    match tako_core::ReleaseArtifact::registry(value) {
        Some(tako_core::ReleaseArtifact::Registry { reference }) => Ok(reference),
        _ => Err("Expected a registry image pinned by digest, e.g. ghcr.io/org/app@sha256:<64 lowercase hex characters>".into()),
    }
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
    pub(super) fn use_placement(
        &mut self,
        repo: &str,
        images: &BTreeMap<String, String>,
        compose: bool,
    ) -> Result<(), String> {
        if self.artifact.is_none() {
            if !images.is_empty() {
                return Err("Unexpected images in the publication placement".into());
            }
            self.registry = Some(repository(repo)?);
        } else if images.is_empty() {
            return Err("The requested Platform version has no published images".into());
        } else {
            repository(repo)?;
            for (name, image) in images {
                let expected = if compose {
                    format!("{repo}-{name}")
                } else if name == "app" && images.len() == 1 {
                    repo.to_owned()
                } else {
                    return Err(
                        "The requested Platform version is not a single application image".into(),
                    );
                };
                if image.split_once('@').map(|(path, _)| path) != Some(expected.as_str()) {
                    return Err(format!(
                        "The published image for '{name}' does not match this project"
                    ));
                }
                if compose {
                    self.service_images
                        .push((name.clone(), digest_image(image)?));
                } else {
                    self.image = Some(digest_image(image)?);
                }
            }
        }
        Ok(())
    }

    pub(super) fn apply(self, config: &mut TakoToml) -> Result<DeployImages, String> {
        if self.registry.is_some() && config.image.is_some() {
            return Err("The project already specifies a registry image. Deploy it directly or provide a buildable project.".into());
        }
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
        Ok(DeployImages {
            require_published: self.platform || self.registry.is_some(),
            registry: self.registry,
            services: overrides,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deploy_registry_and_platform_modes_are_exclusive() {
        use crate::cli::Cli;
        use clap::Parser;
        let parse = |args: &[&str]| {
            Cli::try_parse_from(["tako", "deploy"].into_iter().chain(args.iter().copied()))
        };
        let repo = "localhost:5000/team/app";
        let digest = format!("{repo}@sha256:{}", "a".repeat(64));
        assert!(parse(&["--registry", repo]).is_ok());
        assert!(parse(&["--platform", "--artifact", "v1"]).is_ok());
        assert!(parse(&["--artifact", "v1"]).is_err());
        assert!(parse(&["--platform", "--registry", repo]).is_err());
        assert!(parse(&["--platform", "--image", &digest]).is_err());
        assert!(
            parse(&[
                "--registry",
                repo,
                "--service-image",
                &format!("web={digest}")
            ])
            .is_err()
        );
        for invalid in [
            "app",
            "team/app",
            "https://registry.example/app",
            "localhost:65536/app",
            "ghcr.io/team/app:latest",
            &digest,
            &format!("ghcr.io/{}", "x".repeat(248)),
        ] {
            assert!(repository(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn platform_artifact_distinguishes_single_image_from_compose_app() {
        let artifact = || ImageOverrides {
            platform: true,
            artifact: Some("v1".into()),
            ..Default::default()
        };
        let repo = "ghcr.io/team/project";
        let images = |suffix: &str| {
            BTreeMap::from([(
                "app".to_owned(),
                format!("{repo}{suffix}@sha256:{}", "a".repeat(64)),
            )])
        };
        let single = images("");
        let compose = images("-app");
        assert!(
            artifact()
                .use_placement(repo, &BTreeMap::new(), false)
                .is_err()
        );
        assert!(artifact().use_placement(repo, &single, true).is_err());
        assert!(artifact().use_placement(repo, &compose, false).is_err());
        assert!(artifact().use_placement(repo, &compose, true).is_ok());
        let mut promotion = artifact();
        promotion.use_placement(repo, &single, false).unwrap();
        let mut config = TakoToml::default();
        let selection = promotion.apply(&mut config).unwrap();
        assert_eq!(config.image.as_ref(), single.get("app"));
        assert!(selection.registry.is_none());
        assert!(selection.require_published);
        assert!(
            ImageOverrides {
                registry: Some(repo.into()),
                ..Default::default()
            }
            .apply(&mut config)
            .is_err()
        );
    }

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
            ..Default::default()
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
