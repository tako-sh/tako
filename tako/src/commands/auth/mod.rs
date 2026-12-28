//! Native owners and ordinary deployment clients never require a Console session.
mod discovery;
pub(crate) mod platform;
use crate::context::{Ctx, Ui};
use crate::network::{self, Result};
use crate::output;
use clap::Subcommand;
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{path::PathBuf, time::Duration};

const DEFAULT_ORIGIN: &str = "https://app.tako.sh";
const READ: &str = "workspaces:read";
const PREVIEW: &str = "workspaces:read inventory:preview";

#[derive(Subcommand)]
pub enum AuthCommands {
    /// Sign in to Tako Platform and optionally preview an existing network
    Login {
        /// Print the verification link without opening it
        #[arg(long)]
        no_browser: bool,
        /// Sign in without discovering a local network
        #[arg(long, conflicts_with = "cached")]
        no_import: bool,
        /// Offer a saved inventory without contacting native servers
        #[arg(long)]
        cached: bool,
        /// Join a workspace with delegated permissions from Tako Platform
        #[arg(long, value_name = "SLUG", conflicts_with_all = ["no_import","cached"])]
        workspace: Option<String>,
    },
    /// Set the maximum access a workspace can delegate on this network
    Enable(platform::Enable),
    /// Remove Platform trust directly from the selected network's servers
    Disable,
    /// Check this device's Console session and list workspaces
    Status,
    /// Sign this CLI out of Console and forget its token
    Logout,
}

#[derive(Serialize, Deserialize)]
struct Session {
    origin: String,
    token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    platform: Option<platform::Cached>,
}
#[derive(Deserialize)]
struct Recipient {
    email: String,
}
#[derive(Deserialize)]
struct Codes {
    device_code: String,
    user_code: String,
    interval: u64,
    expires_in: u64,
}
#[derive(Deserialize)]
struct Grant {
    access_token: String,
    scope: String,
}
#[derive(Deserialize, Serialize)]
struct Workspace {
    id: String,
    name: String,
    slug: String,
    role: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    workspaces: Vec<Workspace>,
    next_offset: Option<usize>,
}

fn origin(input: &str) -> Result<String> {
    let url = Url::parse(input).map_err(|_| "Invalid TAKO_CONSOLE_URL")?;
    let local = match url.host_str() {
        Some("localhost" | "[::1]") => true,
        Some(host) => host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback()),
        None => false,
    };
    if !(url.scheme() == "https" || (local && url.scheme() == "http"))
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(
            "TAKO_CONSOLE_URL must be an HTTPS origin. HTTP is allowed only on loopback.".into(),
        );
    }
    Ok(url.origin().ascii_serialization())
}

struct Console {
    origin: String,
    path: PathBuf,
    client: Client,
}
impl Console {
    fn new() -> Result<Self> {
        let base = std::env::var("TAKO_CONSOLE_URL").unwrap_or_else(|_| DEFAULT_ORIGIN.into());
        let origin = origin(&base)?;
        let path = crate::paths::tako_config_dir()?
            .join("console")
            .join(format!(
                "{}.json",
                hex::encode(Sha256::digest(origin.as_bytes()))
            ));
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .user_agent("tako-cli")
            .build()?;
        Ok(Self {
            origin,
            path,
            client,
        })
    }
    fn session_lock(&self) -> Result<std::fs::File> {
        // Keep the lock inode stable across session replacement and logout.
        let lock =
            network::private_file(&crate::paths::tako_config_dir()?.join("console.lock"), true)?;
        lock.lock()?;
        Ok(lock)
    }
    fn replace(&self, session: &Session) -> Result<Option<Session>> {
        let _lock = self.session_lock()?;
        network::private_directory(self.path.parent().unwrap())?;
        let old = self.load()?;
        network::write_json(&self.path, session, true)?;
        Ok(old)
    }
    fn load(&self) -> Result<Option<Session>> {
        if !self.path.try_exists()? {
            return Ok(None);
        }
        let session: Session =
            network::read_bounded_json(network::private_file(&self.path, false)?)?;
        if session.origin != self.origin {
            return Err("Console origin does not match this session.".into());
        }
        Ok(Some(session))
    }
    async fn authorize(&self, ui: Ui, open: bool, scope: &str) -> Result<Session> {
        let response = self
            .client
            .post(format!("{}/api/auth/device/code", self.origin))
            .json(&json!({"client_id":"tako-cli","scope":scope}))
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(format!(
                "Could not start Tako Platform sign-in (HTTP {}).",
                response.status()
            )
            .into());
        }
        let codes: Codes = response
            .json()
            .await
            .map_err(|_| "Invalid sign-in response from Console.")?;
        let code = &codes.user_code;
        if code.len() != 8
            || !code
                .bytes()
                .all(|c| b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789".contains(&c))
            || codes.device_code.is_empty()
            || codes.device_code.len() > 512
        {
            return Err("Invalid sign-in code from Console.".into());
        }
        // Construct every URL from the configured origin. Never launch a URL
        // supplied by the response or forward credentials through redirects.
        let url = format!("{}/device?user_code={code}", self.origin);
        ui.diagnostic(&format!(
            "Open {url}\nApprove only if the code matches: {}-{}",
            &code[..4],
            &code[4..]
        ));
        if open {
            open_browser(&url);
        }
        let poll = async {
            let mut delay = codes.interval.clamp(1, 60);
            loop {
                tokio::time::sleep(Duration::from_secs(delay)).await;
                let body = json!({
                    "device_code":codes.device_code,
                    "client_id":"tako-cli",
                    "grant_type":"urn:ietf:params:oauth:grant-type:device_code",
                });
                let response = self
                    .client
                    .post(format!("{}/api/auth/device/token", self.origin))
                    .json(&body)
                    .send()
                    .await?;
                if response.status().is_success() {
                    let grant: Grant = response
                        .json()
                        .await
                        .map_err(|_| "Invalid Console session.")?;
                    if grant.scope != scope
                        || grant.access_token.is_empty()
                        || grant.access_token.len() > 256
                        || !grant.access_token.bytes().all(|c| c.is_ascii_graphic())
                    {
                        return Err("Unexpected Console grant.".into());
                    }
                    return Ok(Session {
                        origin: self.origin.clone(),
                        token: grant.access_token,
                        platform: None,
                    });
                }
                if response.status() == StatusCode::TOO_MANY_REQUESTS {
                    delay = (delay + 5).min(60);
                    continue;
                }
                let error: serde_json::Value = response
                    .json()
                    .await
                    .map_err(|_| "Could not finish Console sign-in.")?;
                match error["error"].as_str() {
                    Some("authorization_pending") => continue,
                    Some("slow_down") => delay = (delay + 5).min(60),
                    Some("access_denied") => return Err("Console sign-in was denied.".into()),
                    Some("expired_token") => {
                        return Err("Your sign-in code expired. Run tako auth login again.".into());
                    }
                    _ => {
                        return Err(
                            "Could not finish Console sign-in. Run tako auth login again.".into(),
                        );
                    }
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(codes.expires_in.min(600)), poll)
            .await
            .map_err(|_| "Your sign-in code expired. Run tako auth login again.")?
    }

    async fn revoke(&self, session: &Session) -> bool {
        self.client
            .post(format!("{}/api/cli/logout", self.origin))
            .bearer_auth(&session.token)
            .send()
            .await
            .is_ok_and(|r| {
                matches!(
                    r.status(),
                    StatusCode::NO_CONTENT | StatusCode::UNAUTHORIZED
                )
            })
    }

    async fn login(&self, ui: Ui, open: bool, preview: bool) -> Result<Session> {
        let scope = if preview { PREVIEW } else { READ };
        let session = self.authorize(ui, open, scope).await?;
        let old = match self.replace(&session) {
            Ok(old) => old,
            Err(err) => {
                self.revoke(&session).await;
                return Err(err);
            }
        };
        if let Some(old) = old
            && old.token != session.token
            && !self.revoke(&old).await
        {
            ui.diagnostic(
                "Your previous session may still be active. Revoke it from My account in Console.",
            );
        }
        output::success("Signed in to Tako Platform");
        if ui.mode.json {
            ui.json_result(json!({"signedIn":true,"origin":self.origin}))?;
        }
        Ok(session)
    }

    // A device code can be approved in any browser. Confirm the actual
    // recipient on this machine before sending even the network ID.
    fn share(
        &self,
        rt: &tokio::runtime::Runtime,
        ui: Ui,
        session: &Session,
        alias: &crate::config::LocalNetwork,
        cached: bool,
    ) -> Result<()> {
        let url = format!("{}/api/cli/inventory", self.origin);
        let recipient: Recipient = rt.block_on(async {
            self.client.get(&url).bearer_auth(&session.token)
                .send().await?.error_for_status()?.json().await
        }).map_err(|_| {
 "Signed in, but couldn’t confirm the preview recipient. Run tako auth login again."
 })?;
        let email = recipient.email;
        if email.is_empty()
            || email.len() > 320
            || !email.contains('@')
            || email.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return Err("Invalid preview recipient. No inventory was sent.".into());
        }
        let cancel = || {
            let _ = rt.block_on(async {
                self.client
                    .delete(&url)
                    .bearer_auth(&session.token)
                    .send()
                    .await
            });
        };
        ui.diagnostic(&format!("Tako Platform · {} · {}", self.origin, email));
        ui.diagnostic(if cached {
            "Share cached server names and IDs, network ID and database and KV placements. No keys or stored data."
        } else {
            "Share server names and IDs, network ID, database and KV placements, broker health and membership, project and environment names, service names and types, instance counts, CPU and memory usage. No keys, secret values or stored data."
        });
        if !output::confirm(
            &format!(
                "Send a preview of {} to this account?",
                network::network_label(alias)
            ),
            false,
        )? {
            cancel();
            ui.diagnostic("No inventory shared.");
            return Ok(());
        }
        let doc = match discovery::preview(rt, ui, alias, cached) {
            Ok(doc) => doc,
            Err(error) => {
                cancel();
                return Err(error);
            }
        };
        let response = rt.block_on(async {
            self.client
                .post(&url)
                .bearer_auth(&session.token)
                .json(&doc)
                .send()
                .await
        });
        if !response.is_ok_and(|r| r.status() == StatusCode::NO_CONTENT) {
            cancel();
            return Err("Signed in, but couldn’t send the inventory preview. Retry login or use Servers → Import from a file.".into());
        }
        ui.diagnostic(
            "Review the inventory in your browser and choose a workspace to finish connecting.",
        );
        Ok(())
    }

    async fn status(&self, ui: Ui) -> Result<()> {
        let mut signed_in = false;
        let mut workspaces = Vec::new();
        if let Some(session) = self.load()? {
            let mut offset = 0;
            loop {
                let response = self
                    .client
                    .get(format!(
                        "{}/api/cli/workspaces?offset={offset}",
                        self.origin
                    ))
                    .bearer_auth(&session.token)
                    .send()
                    .await?;
                if response.status() == StatusCode::UNAUTHORIZED {
                    workspaces.clear();
                    break;
                }
                if !response.status().is_success() {
                    return Err("Could not check your Console session.".into());
                }
                let page: Page = response
                    .json()
                    .await
                    .map_err(|_| "Invalid workspace list from Console.")?;
                workspaces.extend(page.workspaces);
                let Some(next) = page.next_offset else {
                    signed_in = true;
                    break;
                };
                if next <= offset || next > 1_000_000 {
                    return Err("Invalid workspace pagination.".into());
                }
                offset = next;
            }
        }
        if ui.mode.json {
            return ui.json_result(
                json!({"origin":self.origin,"signedIn":signed_in,"workspaces":workspaces}),
            );
        }
        if !signed_in {
            return ui.data_line("Signed out. Run tako auth login to sign in to Tako Platform.");
        }
        ui.data_line(&format!("Signed in to Tako Platform ({})", self.origin))?;
        for workspace in workspaces {
            let line = format!("{}  {}  {}", workspace.name, workspace.role, workspace.slug);
            ui.data_line(&line.replace(char::is_control, ""))?;
        }
        Ok(())
    }
    async fn logout(&self, ui: Ui) -> Result<()> {
        let mut revoked = true;
        if self.path.try_exists()? {
            let lock = self.session_lock()?;
            if let Some(session) = self.load()? {
                std::fs::remove_file(&self.path)?;
                drop(lock);
                revoked = self.revoke(&session).await;
            }
        }
        if !revoked {
            ui.diagnostic("Removed local credentials. Revoke this session from My account in Console when back online.");
        }
        if ui.mode.json {
            ui.json_result(json!({"signedIn":false,"revoked":revoked}))?;
        } else {
            output::success("Signed out of Tako Platform");
        }
        Ok(())
    }
}

fn open_browser(url: &str) {
    use std::process::{Command, Stdio};
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    if let Ok(mut child) = Command::new(opener)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

pub fn run(ctx: &Ctx, command: AuthCommands) -> Result<()> {
    let console = Console::new()?;
    let rt = tokio::runtime::Runtime::new()?;
    match command {
        AuthCommands::Login {
            no_browser,
            no_import,
            cached,
            workspace,
        } => {
            if let Some(slug) = workspace {
                return platform::login(&console, &rt, ctx.ui, &slug, no_browser);
            }
            let candidate = if no_import {
                None
            } else {
                discovery::candidate(ctx.ui)?
            };
            let session = rt.block_on(console.login(
                ctx.ui,
                !no_browser && ctx.ui.mode.interactive,
                candidate.is_some(),
            ))?;
            if let Some(alias) = candidate {
                console.share(&rt, ctx.ui, &session, &alias, cached)?;
            }
            Ok(())
        }
        AuthCommands::Enable(input) => platform::configure(&console, &rt, ctx.ui, Some(input)),
        AuthCommands::Disable => platform::configure(&console, &rt, ctx.ui, None),
        AuthCommands::Status => rt.block_on(console.status(ctx.ui)),
        AuthCommands::Logout => rt.block_on(console.logout(ctx.ui)),
    }
}

#[test]
fn console_origins_are_pinned_to_https_or_loopback() {
    assert_eq!(
        origin("https://example.test/").unwrap(),
        "https://example.test"
    );
    for good in ["http://127.0.0.1:9901", "http://[::1]", "http://localhost"] {
        assert!(origin(good).is_ok());
    }
    for bad in [
        "http://example.test",
        "https://example.test/login",
        "https://user@example.test",
        "https://x/#token",
        "file:///",
        "https://x/?test",
    ] {
        assert!(origin(bad).is_err());
    }
}
