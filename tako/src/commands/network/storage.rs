use crate::{
    context::Ctx,
    network::{self, Result, records},
    output,
};
use std::io::Read;
use tako_core::{StorageBinding, StorageProvider};
use tako_network::shared::{NETWORK_STORE, RecordKind};

#[derive(clap::Subcommand)]
pub enum Commands {
    /// Connect a private bucket or rotate its access keys
    Set {
        #[arg(long)]
        network: Option<String>,
        #[arg(long)]
        endpoint: String,
        #[arg(long)]
        bucket: String,
        #[arg(long, default_value = "auto")]
        region: String,
        #[arg(long)]
        path_style: bool,
        /// Read the access key ID and secret key on two lines
        #[arg(long)]
        credentials_stdin: bool,
    },
    /// Show the connected destination without credentials
    Show {
        #[arg(long)]
        network: Option<String>,
    },
}

fn credentials(mut input: impl Read) -> Result<(String, String)> {
    let mut data = zeroize::Zeroizing::new(String::new());
    input.by_ref().take(8193).read_to_string(&mut data)?;
    let mut lines = data.lines();
    match (lines.next(), lines.next(), lines.next()) {
        (Some(id), Some(secret), None)
            if data.len() <= 8192 && !id.trim().is_empty() && !secret.trim().is_empty() =>
        {
            Ok((id.into(), secret.into()))
        }
        _ => Err("Expected the S3 access key ID and secret key on two lines.".into()),
    }
}

pub fn run(ctx: &Ctx, cmd: Commands) -> Result<()> {
    let name = match &cmd {
        Commands::Show { network } | Commands::Set { network, .. } => network.as_deref(),
    };
    let alias = network::resolve_network(ctx.ui, name)?;
    let profile = network::load_profile(&alias)?;
    super::require_full_client(&profile)?;
    let kind = RecordKind::NetworkStorage;
    let binding = match cmd {
        Commands::Show { .. } => {
            let mut values = records::read(&alias, kind, ctx.is_dry_run())?;
            let value = values
                .remove(NETWORK_STORE)
                .ok_or("No storage connected. Run `tako network storage set`.")?;
            serde_json::from_str::<StorageBinding>(&value)?
        }
        Commands::Set {
            endpoint,
            bucket,
            region,
            path_style,
            credentials_stdin,
            ..
        } => {
            let (access, secret) = if ctx.is_dry_run() {
                ("dry-run".into(), "dry-run".into())
            } else if credentials_stdin {
                credentials(std::io::stdin().lock())?
            } else {
                (
                    output::password_field("S3 access key ID")?,
                    output::password_field("S3 secret access key")?,
                )
            };
            let binding = StorageBinding {
                provider: StorageProvider::S3,
                resource: Some(profile.snapshot().network.id.to_string()),
                bucket: Some(bucket),
                endpoint: Some(endpoint.trim_end_matches('/').into()),
                region: Some(region),
                force_path_style: path_style,
                access_key_id: Some(access),
                secret_access_key: Some(secret),
                signing_key: None,
                path: None,
                public_base_url: None,
            };
            tako_storage::s3(&binding)?;
            if !ctx.is_dry_run() {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?
                    .block_on(tako_storage::check_network(&binding))?;
                let value = zeroize::Zeroizing::new(serde_json::to_string(&binding)?);
                records::mutate(
                    &alias,
                    kind,
                    NETWORK_STORE,
                    Some(&value),
                    records::Expected::Storage(&binding),
                )?;
            }
            binding
        }
    };
    let dest = tako_core::BackupDestination::of(&binding);
    let label = if ctx.is_dry_run() {
        "Network storage (dry run)"
    } else {
        "Network storage"
    };
    super::finish(
        ctx.ui,
        &format!(
            "{label} for {} · {} at {}",
            alias.alias,
            dest.bucket.as_deref().unwrap_or_default(),
            dest.endpoint.as_deref().unwrap_or_default()
        ),
        serde_json::json!({"network":alias.alias,"storage":dest,"dry_run":ctx.is_dry_run()}),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn network_storage_stdin_is_exactly_one_pair() {
        assert_eq!(
            super::credentials("a\r\nb\r\n".as_bytes()).unwrap(),
            ("a".into(), "b".into())
        );
        for bad in ["", "a", "a\n\n", "a\nb\nc"] {
            assert!(super::credentials(bad.as_bytes()).is_err());
        }
    }
}
