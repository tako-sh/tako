//! The browser authenticates the member. The native key authenticates this
//! particular client. Neither credential alone authorizes a deployment.
use super::{Console, Session};
use crate::config::LocalNetworks;
use crate::context::Ui;
use crate::network::{self, Profile, Result};
use crate::output;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use tako_network::{
    DeviceId, DeviceKind, LocalDeviceKeys, NetworkId, Permissions, ProjectEnv, ServerInfo,
    api::{RpcRequest, RpcResponse, SignedRequest},
    platform::{Access, Claims, Grant, Trust},
};
use tokio::runtime::Runtime;
mod artifacts;
pub(crate) use artifacts::placement;

#[derive(clap::Args)]
pub struct Enable {
    /// Workspace slug from the Console URL
    workspace: String,
    /// Allow delegation of deploy and rollback for PROJECT/ENV. Repeat for more.
    #[arg(long, value_name = "PROJECT/ENV")]
    deploy: Vec<ProjectEnv>,
    /// Allow delegation of project secret reads for PROJECT/ENV
    #[arg(long, value_name = "PROJECT/ENV")]
    read_secrets: Vec<ProjectEnv>,
    /// Allow delegation of project secret reads and writes for PROJECT/ENV
    #[arg(long, value_name = "PROJECT/ENV")]
    write_secrets: Vec<ProjectEnv>,
    /// Display the link without launching a browser
    #[arg(long)]
    no_browser: bool,
}

#[derive(Deserialize)]
struct Setup {
    workspace: String,
    network: NetworkId,
    key: String,
}

#[derive(Deserialize)]
struct Discovery {
    workspace: String,
    network: NetworkId,
    member: String,
    key: String,
    issuer: DeviceId,
    server: ServerInfo,
    access: Access,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Cached {
    workspace: String,
    member: String,
    key: String,
    grant: Grant,
}

fn verify(
    grant: &Grant,
    workspace: &str,
    member: &str,
    key: &str,
    network: &NetworkId,
    device: &DeviceId,
) -> Result<Claims> {
    // The server enforces the operator's maximum. The CLI verifies issuer,
    // recipient and lifetime, including when Console is offline.
    let claims: Claims = serde_json::from_str(&grant.payload)?;
    let trust = Trust {
        workspace: workspace.into(),
        key: key.into(),
        access: claims.access,
    };
    let verified = grant.verify(&trust, network, device, network::now()?)?;
    if verified.member != member {
        return Err("Platform membership changed. Sign in again.".into());
    }
    Ok(verified)
}

async fn post<T: DeserializeOwned>(
    console: &Console,
    session: &Session,
    body: serde_json::Value,
) -> Result<T> {
    let response = console
        .client
        .post(format!("{}/api/cli/platform", console.origin))
        .bearer_auth(&session.token)
        .json(&body)
        .send()
        .await?;
    let status = response.status();
    if !status.is_success() {
        let error = response
            .json::<serde_json::Value>()
            .await
            .unwrap_or_default();
        let message = error["error"]
            .as_str()
            .unwrap_or("Check your workspace and sign in again.");
        return Err(format!(
            "Platform access denied ({status}). {}",
            message
                .chars()
                .filter(|c| !c.is_control())
                .take(210)
                .collect::<String>()
        )
        .into());
    }
    Ok(response.json().await?)
}

fn authorize(
    console: &Console,
    rt: &Runtime,
    ui: Ui,
    no_browser: bool,
    purpose: &str,
    slug: &str,
) -> Result<Session> {
    if slug.is_empty()
        || slug.len() > 128
        || !slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
    {
        return Err("Use the workspace slug from the Console URL.".into());
    }
    rt.block_on(console.authorize(
        ui,
        !no_browser && ui.mode.interactive,
        &format!("platform:{purpose}:{slug}"),
    ))
}

fn describe(access: &Access) -> String {
    let mut lines = Vec::new();
    for (label, scopes) in [
        ("Deploy and roll back", &access.deploy),
        ("Read project secrets", &access.read),
        ("Write project secrets", &access.write),
    ] {
        if !scopes.is_empty() {
            let targets = scopes
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!("  {label}  {targets}"));
        }
    }
    lines.join("\n")
}

fn install(profile: &Profile, trust: Option<Trust>) -> Result<()> {
    let mut failed = vec![];
    let servers = network::client::trusted_servers(profile)?;
    if servers.is_empty() {
        return Err("No servers to configure.".into());
    }
    for id in servers.keys() {
        let result = network::client::call(
            profile,
            id,
            RpcRequest::ConfigurePlatform {
                trust: trust.clone(),
            },
        );
        if !matches!(result, Ok(RpcResponse::PlatformConfigured)) {
            failed.push(id.to_string());
        }
    }
    if !failed.is_empty() {
        return Err(format!("Platform trust was not updated on {}. Other servers may already have applied it. Retry when every server is reachable.",failed.join(", ")).into());
    }
    Ok(())
}

pub(super) fn configure(
    console: &Console,
    rt: &Runtime,
    ui: Ui,
    input: Option<Enable>,
) -> Result<()> {
    if ui.mode.dry_run {
        return ui.data_line("Would change Platform trust on the selected network.");
    }
    if !ui.mode.interactive {
        return Err("Configuring Platform trust requires an interactive terminal.".into());
    }
    let local = network::resolve_network(ui, None)?;
    let profile = network::client::refresh(&local)?;
    crate::commands::network::require_full_client(&profile)?;
    let Some(input) = input else {
        if output::confirm(
            &format!(
                "Disable all Platform grants on {}?",
                network::network_label(&local)
            ),
            false,
        )? {
            install(&profile, None)?;
            output::success("Platform access disabled on every server");
        }
        return Ok(());
    };
    let access = Access {
        deploy: input.deploy.into_iter().collect(),
        read: input
            .read_secrets
            .into_iter()
            .chain(input.write_secrets.iter().cloned())
            .collect(),
        write: input.write_secrets.into_iter().collect(),
    };
    access.validate().map_err(
        |_| "Choose at least one permission with --deploy, --read-secrets or --write-secrets.",
    )?;
    let issuer = network::client::available_server(&profile)?;
    let servers = network::client::trusted_servers(&profile)?;
    let server = servers
        .get(&issuer)
        .ok_or("No enrollment server is available.")?;
    let session = authorize(console, rt, ui, input.no_browser, "setup", &input.workspace)?;
    let result = (|| -> Result<()> {
        let setup: Setup = rt.block_on(post(console, &session, json!({"type":"discover"})))?;
        if setup.network != profile.snapshot().network.id {
            return Err("That workspace belongs to a different network.".into());
        }
        let trust = Trust {
            workspace: setup.workspace,
            key: setup.key,
            access,
        };
        trust.validate()?;
        let endpoint = std::net::SocketAddr::new(server.wireguard_endpoint.ip(), server.https_port);
        ui.diagnostic(&format!(
            "{} · {} · {} servers\nSigning key {}\nEnrollment endpoint {endpoint}\n{}",
            console.origin,
            input.workspace,
            servers.len(),
            trust.key,
            describe(&trust.access)
        ));
        ui.diagnostic("Platform can issue these permissions to teammates. Deployment can run code with access to the environment’s secrets. This replaces the previous policy.");
        if !output::confirm(
            "Share this public server identity and enable Platform access?",
            false,
        )? {
            return Ok(());
        }
        let confirmed: Setup = rt.block_on(post(
            console,
            &session,
            json!({
                "type":"enable", "network":setup.network, "key":trust.key,
                "access":trust.access,"issuer":issuer,"server":server,
            }),
        ))?;
        if confirmed.network != setup.network
            || confirmed.key != trust.key
            || confirmed.workspace != trust.workspace
        {
            return Err("Platform configuration changed during setup. Review it again.".into());
        }
        install(&profile, Some(trust))?;
        output::success(
            "Platform enabled. Grant access in Console under Services → Project → Access.",
        );
        Ok(())
    })();
    rt.block_on(console.revoke(&session));
    result
}

pub(super) fn login(
    console: &Console,
    rt: &Runtime,
    ui: Ui,
    slug: &str,
    no_browser: bool,
) -> Result<()> {
    if ui.mode.dry_run {
        return ui.data_line("Would join a Platform workspace.");
    }
    let mut session = authorize(console, rt, ui, no_browser, "access", slug)?;
    let result = join(console, rt, ui, &mut session);
    if result.is_err() {
        rt.block_on(console.revoke(&session));
    }
    result
}

fn join(console: &Console, rt: &Runtime, ui: Ui, session: &mut Session) -> Result<()> {
    let d: Discovery = rt.block_on(post(console, session, json!({"type":"discover"})))?;
    d.server.validate()?;
    d.access.validate()?;
    let networks = LocalNetworks::load()?;
    let existing = networks.networks.get(&d.network.to_string());
    let mut fresh = None;
    let device = if let Some(local) = existing {
        let profile = network::load_profile(local)?;
        let id = profile.request().device_id_for(&d.network)?;
        if network::client::trusted_servers(&profile)?.get(&d.issuer) != Some(&d.server) {
            return Err("The enrollment server does not match the local network pins.".into());
        }
        if matches!(profile, Profile::Active { .. })
            && profile.snapshot().permissions(&id, network::now()?)?
                != &(Permissions::Platform {
                    workspace: d.workspace.clone(),
                    member: d.member.clone(),
                })
        {
            return Err("This network already has a different local identity. Use a separate Tako home for Platform access.".into());
        }
        id
    } else {
        let keys = LocalDeviceKeys::generate()?;
        let id = keys.device_id(&d.network, DeviceKind::Laptop)?;
        let request = keys.enrollment_request(
            Some(d.network.clone()),
            DeviceKind::Laptop,
            format!("platform-{}", &id.to_string()[..12]).parse()?,
        )?;
        fresh = Some((keys, request));
        id
    };
    let grant: Grant = rt.block_on(post(
        console,
        session,
        json!({"type":"grant","network":d.network,"device":device}),
    ))?;
    let claims = verify(&grant, &d.workspace, &d.member, &d.key, &d.network, &device)?;
    let local = if let Some((keys, request)) = fresh {
        let signed = SignedRequest::sign_with_grant(
            &keys,
            d.network.clone(),
            d.issuer.clone(),
            DeviceKind::Laptop,
            network::now()?,
            RpcRequest::JoinPlatform(Box::new(request.clone())),
            Some(grant.clone()),
        )?;
        let RpcResponse::Pending(pending) = network::client::send(&d.server, &signed)? else {
            return Err("Unexpected Platform enrollment response.".into());
        };
        if pending.snapshot.network.id != d.network
            || pending.issuer != d.issuer
            || pending.request != request
            || pending.trusted_servers.get(&d.issuer) != Some(&d.server)
        {
            return Err("The server returned a different network or device.".into());
        }
        pending.validate_for(&keys, network::now()?)?;
        network::store_keys(&request.request_id, &keys)?;
        network::save_profile(&Profile::Pending { profile: pending })?
    } else {
        existing.ok_or("Missing local Platform identity.")?.clone()
    };
    network::client::activate_platform(&local, &claims, &grant)?;
    session.platform = Some(Cached {
        workspace: d.workspace,
        member: d.member,
        key: d.key,
        grant,
    });
    if let Some(old) = console.replace(session)?
        && old.token != session.token
        && !rt.block_on(console.revoke(&old))
    {
        ui.diagnostic(
            "Your previous session may still be active. Revoke it from My account in Console.",
        );
    }
    if ui.mode.json {
        return ui.json_result(
            json!({"signedIn":true,"network":local.id,"alias":local.alias,"access":claims.access}),
        );
    }
    output::success(&format!(
        "Connected to {} through Tako Platform",
        network::network_label(&local)
    ));
    ui.diagnostic(&describe(&claims.access));
    Ok(())
}

/// Reuse the bounded lease offline. Refresh on demand, with a lock so parallel
/// release uploads do not race to rotate the same cache file.
pub(crate) fn lease(
    permissions: &Permissions,
    network: &NetworkId,
    device: &DeviceId,
) -> Result<Option<(Grant, Access)>> {
    let Permissions::Platform { workspace, member } = permissions else {
        return Ok(None);
    };
    let console = Console::new()?;
    let _lock = console.session_lock()?;
    let mut session = console
        .load()?
        .ok_or("Sign in with tako auth login --workspace <slug>.")?;
    let cached = session
        .platform
        .as_ref()
        .filter(|c| c.workspace == *workspace && c.member == *member)
        .ok_or("Sign in to the correct workspace with tako auth login --workspace <slug>.")?;
    let key = cached.key.clone();
    if let Ok(active) = verify(&cached.grant, workspace, member, &key, network, device) {
        return Ok(Some((cached.grant.clone(), active.access)));
    }
    // A management call may be inside the deployment Tokio runtime.
    let grant = std::thread::scope(|scope| {
        scope
            .spawn(|| -> std::result::Result<Grant, String> {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| e.to_string())?;
                rt.block_on(post(
                    &console,
                    &session,
                    json!({"type":"grant","device":device,"network":network}),
                ))
                .map_err(|e| e.to_string())
            })
            .join()
    })
    .map_err(|_| "Platform grant refresh failed.")??;
    let claims = verify(&grant, workspace, member, &key, network, device)?;
    session.platform.as_mut().unwrap().grant = grant.clone();
    network::write_json(&console.path, &session, true)?;
    Ok(Some((grant, claims.access)))
}

pub(crate) fn for_profile(profile: &Profile) -> Result<Option<(Grant, Access)>> {
    let Profile::Active { profile } = profile else {
        return Ok(None);
    };
    let network = &profile.snapshot.network.id;
    let device = profile.request.device_id_for(network)?;
    lease(
        profile.snapshot.permissions(&device, network::now()?)?,
        network,
        &device,
    )
}
