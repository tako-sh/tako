//! CI publication. The selected builder (native by default on capable Linux
//! hosts, otherwise Buildx) publishes directly and reports the immutable
//! registry digest. No server discovery or deployment credentials.
use std::collections::BTreeMap;
use std::path::Path;

use super::super::project::source_bundle_root;
use super::{TakoToml, output};
use crate::commands::project_context;

#[derive(Debug, clap::Args)]
pub(crate) struct BuildOptions {
    /// Tagged destination for the image or the Compose service repositories
    #[arg(long, value_name="REGISTRY/NAME:TAG", value_parser=tagged_repository)]
    push: String,

    /// Target Linux platform. Repeat to build more than one. Defaults to both
    #[arg(long="platform", value_parser=["linux/amd64", "linux/arm64"], default_values=["linux/amd64","linux/arm64"])]
    platforms: Vec<String>,

    /// Select the release hook and non-secret Compose variables for this environment
    #[arg(long, default_value = "production")]
    env: String,
}

#[derive(serde::Serialize)]
#[serde(untagged)]
enum Published {
    Image { image: String },
    Compose { images: BTreeMap<String, String> },
}

impl BuildOptions {
    pub(crate) fn run(
        mut self,
        config_path: Option<&Path>,
        json: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let project = project_context::resolve_existing(config_path)?;
        let config = TakoToml::load_from_file(&project.config_path)?;
        self.platforms.sort();
        self.platforms.dedup();
        let runtime = tokio::runtime::Runtime::new()?;
        let published = runtime.block_on(self.publish(&project.project_dir, &config))?;
        if json {
            return output::json_result(serde_json::to_value(published)?);
        }
        match published {
            Published::Image { image } => output::success(&format!("Published {image}")),
            Published::Compose { images } => {
                for (service, image) in images {
                    output::success(&format!("Published {service}={image}"));
                }
            }
        }
        Ok(())
    }

    async fn publish(&self, project: &Path, config: &TakoToml) -> Result<Published, String> {
        if config.image.is_some() {
            return Err("This project already specifies a registry image. Use tako deploy or provide a buildable project.".into());
        }
        if let Some(compose) = &config.compose {
            let source = source_bundle_root(project, "container");
            let vars = super::build_manifest_env_vars(
                config.get_merged_vars(&self.env),
                Default::default(),
                &self.env,
                "container",
            );
            let images = tako_compose::push_compose_images(
                project,
                &source,
                compose,
                &self.platforms,
                &vars,
                &self.push,
            )
            .await?;
            return Ok(Published::Compose { images });
        }

        let super::StagedImage {
            workspace,
            context,
            file,
            ..
        } = super::stage_image(project, config, &self.env).await?;
        let mut native_error = None;
        if self
            .platforms
            .iter()
            .all(|platform| tako_compose::native_builder_supports_platform(platform))
        {
            let reference = tako_builder::ImageRef::parse(&self.push)
                .map_err(|e| format!("Publish {}: {e}", self.push))?;
            let mut images = Vec::with_capacity(self.platforms.len());
            let mut unsupported = false;
            for platform in &self.platforms {
                let mut options = tako_builder::BuildOptions::new(&context);
                options.dockerfile = Some(Path::new(&file).to_path_buf());
                options.capture_output = true;
                options.platform = tako_builder::Platform::parse(platform)
                    .map_err(|e| format!("Publish {} for {platform}: {e}", self.push))?;
                match tako_builder::build(options).await {
                    Ok(image) => images.push(image),
                    Err(error) => {
                        let message = format!("Publish {} for {platform}: {error}", self.push);
                        if tako_builder::is_unsupported_feature_error(&message) {
                            output::warning(&format!(
                                "Native image builder does not support this Dockerfile; falling back to Buildx: {message}"
                            ));
                            native_error = Some(message);
                            unsupported = true;
                            break;
                        }
                        return Err(message);
                    }
                }
            }
            if !unsupported {
                let digest = tako_builder::push_images(&images, &reference)
                    .await
                    .map_err(|e| format!("Publish {}: {e}", self.push))?;
                let image = published_digest_reference(&self.push, &digest)?;
                return Ok(Published::Image { image });
            }
        }
        let docker_result: Result<Published, String> = async {
            // Keep metadata outside the source tree and the Dockerfile's COPY context.
            let metadata = workspace.path().join("metadata.json");
            tako_compose::buildx(
                &context,
                &[
                    "build",
                    "--output",
                    tako_compose::REGISTRY_OUTPUT,
                    "--tag",
                    &self.push,
                    "--platform",
                    &self.platforms.join(","),
                    "--file",
                    &file,
                    "--metadata-file",
                    metadata
                        .to_str()
                        .ok_or("Buildx metadata path must be UTF-8")?,
                    ".",
                ],
            )
            .await
            .map_err(|error| format!("Publish {}: {error}", self.push))?;
            let bytes = std::fs::read(metadata)
                .map_err(|e| format!("Read published image metadata: {e}"))?;
            let image = published_reference(&self.push, &bytes)?;
            Ok(Published::Image { image })
        }
        .await;
        docker_result.map_err(|error| match native_error {
            Some(native) => format!("{native}; Docker fallback failed: {error}"),
            None => error,
        })
    }
}

fn tagged_repository(value: &str) -> Result<String, String> {
    let error = "Use a tagged repository, e.g. ghcr.io/org/app:revision";
    let (name, tag) = value.rsplit_once(':').ok_or(error)?;
    let (registry, repository) = name.split_once('/').ok_or(error)?;
    if registry.is_empty()
        || registry.starts_with(['-', '.', ':'])
        || !registry
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b".-:".contains(&c))
        || repository.split('/').any(|part| {
            part.is_empty()
                || part.starts_with(['.', '-', '_'])
                || !part
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c))
        })
        || tag.is_empty()
        || tag.len() > 128
        || tag.starts_with(['.', '-'])
        || !tag
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
    {
        return Err(error.into());
    }
    Ok(value.into())
}

fn published_reference(tagged: &str, metadata: &[u8]) -> Result<String, String> {
    let result: serde_json::Value =
        serde_json::from_slice(metadata).map_err(|_| "Invalid Buildx metadata")?;
    let digest = result["containerimage.digest"]
        .as_str()
        .ok_or("Buildx did not report a registry image digest")?;
    published_digest_reference(tagged, digest)
}

fn published_digest_reference(tagged: &str, digest: &str) -> Result<String, String> {
    tako_compose::image_bundle::validate_image_id(digest)?;
    let (name, _) = tagged.rsplit_once(':').ok_or("Expected a tagged image")?;
    Ok(format!("{name}@{digest}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_registry_index_digest_and_keeps_registry_port() {
        let tagged = "localhost:5000/team/app:ci";
        assert_eq!(tagged_repository(tagged).unwrap(), tagged);
        let digest = format!("sha256:{}", "a".repeat(64));
        let metadata = serde_json::json!({"containerimage.digest": digest, "containerimage.config.digest":"sha256:wrong"});
        assert_eq!(
            published_reference(tagged, metadata.to_string().as_bytes()).unwrap(),
            format!("localhost:5000/team/app@{digest}")
        );
        assert!(
            published_reference(
                tagged,
                br#"{"containerimage.config.digest":"sha256:wrong"}"#
            )
            .is_err()
        );
        assert!(published_reference(tagged, br#"{"containerimage.digest":"sha256:bad"}"#).is_err());
    }

    #[test]
    fn rejects_missing_tags_digests_and_credential_urls() {
        for invalid in [
            "localhost:5000/team/app",
            "ghcr.io/app:",
            "ghcr.io/app@sha256:abcd",
            "https://user:password@example.com/name:ci",
            "-f/name:tag",
            "ghcr.io/app:bad tag",
        ] {
            assert!(tagged_repository(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn cli_defaults_to_both_platforms_and_supports_one() {
        use crate::cli::{Cli, Commands};
        use clap::Parser;
        let parse = |args: &[&str]| {
            let cli = Cli::try_parse_from(args).unwrap();
            let Some(Commands::Build(options)) = cli.command else {
                panic!("Expected build")
            };
            options
        };
        let default = parse(&["tako", "build", "--push", "ghcr.io/org/app:ci"]);
        assert_eq!(default.platforms, ["linux/amd64", "linux/arm64"]);
        let single = parse(&[
            "tako",
            "build",
            "--push",
            "ghcr.io/org/app:ci",
            "--platform",
            "linux/arm64",
        ]);
        assert_eq!(single.platforms, ["linux/arm64"]);
        assert!(
            Cli::try_parse_from([
                "tako",
                "build",
                "--push",
                "ghcr.io/org/app:ci",
                "--platform",
                "darwin/arm64"
            ])
            .is_err()
        );
    }
}
