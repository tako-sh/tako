//! CI publication. The selected builder (native by default on capable Linux
//! hosts, otherwise Buildx) publishes directly and reports the immutable
//! registry digest. No server discovery or deployment credentials.
use std::collections::BTreeMap;
use std::path::Path;

use super::super::project::source_bundle_root;
use super::{TakoToml, output};
use crate::commands::project_context;
use crate::context::Ctx;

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
    pub(super) fn for_deploy(
        repository: &str,
        env: &str,
        groups: &[super::ImageBuildGroup],
    ) -> Result<Self, String> {
        let [group] = groups else {
            return Err("Publishing requires one shared build for all target servers".into());
        };
        // Unique tags keep concurrent deployments from replacing each other's
        // registry retention roots. Only the immutable digest reaches a server.
        let nonce = getrandom::u64().map_err(|e| e.to_string())?;
        Ok(Self {
            push: tagged_repository(&format!("{repository}:tako-{nonce:016x}"))?,
            platforms: group.target_labels.clone(),
            env: env.to_owned(),
        })
    }

    pub(crate) fn run(mut self, ctx: &Ctx) -> Result<(), Box<dyn std::error::Error>> {
        let project = project_context::resolve_existing(ctx.config())?;
        let config = TakoToml::load_from_file(&project.config_path)?;
        self.platforms.sort();
        self.platforms.dedup();
        let runtime = tokio::runtime::Runtime::new()?;
        let published = runtime.block_on(self.publish(&project.project_dir, &config))?;
        if ctx.is_json() {
            return ctx.ui.json_result(serde_json::to_value(published)?);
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
            let images = self
                .publish_compose(project, config, compose, false)
                .await?;
            return Ok(Published::Compose { images });
        }

        let staged = super::stage_image(project, config, &self.env).await?;
        let image = self.publish_image(config, staged).await?;
        Ok(Published::Image { image })
    }

    pub(super) async fn publish_compose(
        &self,
        project: &Path,
        config: &TakoToml,
        compose: &tako_core::compose::ComposeConfig,
        for_deploy: bool,
    ) -> Result<BTreeMap<String, String>, String> {
        let source = source_bundle_root(project, "container");
        let vars = super::build_manifest_env_vars(
            config.get_merged_vars(&self.env),
            Default::default(),
            &self.env,
            "container",
        );
        tako_compose::push_compose_images(
            project,
            &source,
            compose,
            &self.platforms,
            &vars,
            &self.push,
            for_deploy,
        )
        .await
    }

    pub(super) async fn publish_image(
        &self,
        config: &TakoToml,
        staged: super::StagedImage,
    ) -> Result<String, String> {
        let super::StagedImage {
            workspace,
            context,
            file,
            ..
        } = staged;
        let mut native_error = None;
        let builder =
            tako_compose::BuilderChoice::select(self.platforms.iter().map(String::as_str))?;
        if builder.uses_native() {
            let reference = tako_builder::ImageRef::parse(&self.push)
                .map_err(|e| format!("Publish {}: {e}", self.push))?;
            let mut images = Vec::with_capacity(self.platforms.len());
            for platform in &self.platforms {
                let mut options = tako_builder::BuildOptions::new(&context);
                options.dockerfile = Some(Path::new(&file).to_path_buf());
                options.capture_output = true;
                options.platform = tako_builder::Platform::parse(platform)
                    .map_err(|e| format!("Publish {} for {platform}: {e}", self.push))?;
                match tako_builder::build(options).await {
                    Ok(image) => images.push(image),
                    Err(error) if builder.can_fallback(&error) => {
                        let message = format!("Publish {} for {platform}: {error}", self.push);
                        output::warning(&format!(
                            "Native image builder does not support this Dockerfile; falling back to Buildx: {message}"
                        ));
                        native_error = Some(message);
                        break;
                    }
                    Err(error) => {
                        return Err(format!("Publish {} for {platform}: {error}", self.push));
                    }
                }
            }
            if native_error.is_none() {
                let digest = tako_builder::push_images(&images, &reference)
                    .await
                    .map_err(|e| format!("Publish {}: {e}", self.push))?;
                return published_digest_reference(&self.push, &digest);
            }
        }
        let docker_result: Result<String, String> = async {
            // Keep metadata outside the source tree and the Dockerfile's COPY context.
            let metadata = workspace.path().join("metadata.json");
            tako_compose::buildx(
                &context,
                super::buildkit::select(config).await.as_deref(),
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
            published_reference(&self.push, &bytes)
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
    fn deploy_publication_groups_platforms_once() {
        let targets = [
            ("a".into(), "linux/arm64".into()),
            ("b".into(), "linux/amd64".into()),
            ("c".into(), "linux/amd64".into()),
        ];
        let groups = crate::commands::deploy::task_tree::build_image_target_groups(&targets, true);
        let repo = "localhost:5000/team/app";
        let options = BuildOptions::for_deploy(repo, "production", &groups).unwrap();
        assert_eq!(options.platforms, ["linux/amd64", "linux/arm64"]);
        let digest = format!("sha256:{}", "b".repeat(64));
        assert_eq!(
            published_digest_reference(&options.push, &digest).unwrap(),
            format!("{repo}@{digest}")
        );
        let split = crate::commands::deploy::task_tree::build_image_target_groups(&targets, false);
        assert!(BuildOptions::for_deploy(repo, "production", &split).is_err());
    }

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
