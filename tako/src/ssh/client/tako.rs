use std::time::Duration;

use tako_core::{Command, Response, ServerRuntimeInfo};

use super::*;

#[cfg(test)]
pub(super) const INSTALL_SERVER_SCRIPT: &str =
    include_str!("../../../../scripts/install-tako-server.sh");
impl SshClient {
    pub async fn tako_restart(&self) -> SshResult<()> {
        self.exec_checked(&Self::tako_restart_command()).await?;
        Ok(())
    }

    pub fn run_as_root(command: &str) -> String {
        format!(
            "if [ \"$(id -u)\" -eq 0 ]; then {0}; elif command -v sudo >/dev/null 2>&1; then sudo {0}; else echo \"error: this operation requires root privileges (run as root or install/configure sudo)\" >&2; exit 1; fi",
            command
        )
    }

    pub(super) fn tako_restart_command() -> String {
        Self::run_as_root(&format!("{TAKO_SERVER_SERVICE_HELPER} restart"))
    }

    pub(super) fn tako_reload_command() -> String {
        Self::run_as_root(&format!("{TAKO_SERVER_SERVICE_HELPER} reload"))
    }

    pub(super) fn tako_service_status_command() -> &'static str {
        "if command -v systemctl >/dev/null 2>&1; then tako_service_state=$(systemctl is-active tako-server 2>/dev/null) || true; printf '%s\\n' \"${tako_service_state:-unknown}\"; else echo unknown; fi"
    }

    pub async fn tako_reload(&self) -> SshResult<()> {
        self.exec_checked(&Self::tako_reload_command()).await?;
        Ok(())
    }

    pub async fn tako_status(&self) -> SshResult<String> {
        let list_probe = r#"{"command":"list"}"#;
        if self.tako_command_raw(list_probe).await.is_ok() {
            return Ok("active".to_string());
        }

        let output = self.exec(Self::tako_service_status_command()).await?;
        Ok(output.stdout.trim().to_string())
    }

    async fn tako_command_allow_incompatible(
        &self,
        json_command: &str,
        allow_incompatible: bool,
    ) -> SshResult<String> {
        if !allow_incompatible {
            self.ensure_tako_hello().await?;
        }
        self.tako_command_raw(json_command).await
    }

    async fn tako_command_raw(&self, json_command: &str) -> SshResult<String> {
        let mut payload = String::with_capacity(json_command.len() + 1);
        payload.push_str(json_command);
        payload.push('\n');
        let output = self
            .exec_checked_with_stdin(Self::socket_request_command(), payload.as_bytes())
            .await?;
        Self::extract_socket_stdout(output)
    }

    // Select the transport before sending any bytes. Older installations
    // still need their existing nc to enter upgrade mode for the first time.
    pub(super) fn socket_request_command() -> &'static str {
        r#"if /usr/local/bin/tako-server --help </dev/null | grep -q -- --socket-request; then
  exec /usr/local/bin/tako-server --socket-request
else
  nc -U /var/run/tako/tako.sock | head -n 1
fi"#
    }

    pub(super) fn extract_socket_stdout(output: CommandOutput) -> SshResult<String> {
        if output.stdout.trim().is_empty() {
            let stderr = output.stderr.trim();
            if stderr.is_empty() {
                return Err(SshError::CommandFailed(
                    "tako-server socket returned an empty response".to_string(),
                ));
            }
            return Err(SshError::CommandFailed(stderr.to_string()));
        }
        Ok(output.stdout)
    }

    async fn ensure_tako_hello(&self) -> SshResult<()> {
        if self
            .tako_hello_checked
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Ok(());
        }

        let cmd = Command::Hello {
            protocol_version: tako_core::PROTOCOL_VERSION,
        };
        let json =
            serde_json::to_string(&cmd).map_err(|e| SshError::CommandFailed(e.to_string()))?;
        let mut last_error: Option<SshError> = None;

        for attempt in 0..5 {
            let response_str = match self.tako_command_raw(&json).await {
                Ok(v) => v,
                Err(e) => {
                    last_error = Some(e);
                    if attempt < 4 {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                    return Err(last_error.unwrap_or_else(|| {
                        SshError::CommandFailed("tako-server handshake failed".to_string())
                    }));
                }
            };

            let response: Response = match serde_json::from_str(&response_str) {
                Ok(value) => value,
                Err(e) if e.is_eof() && attempt < 4 => {
                    last_error = Some(SshError::CommandFailed(e.to_string()));
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
                Err(e) => return Err(SshError::CommandFailed(e.to_string())),
            };

            Self::interpret_hello_response(&response).map_err(SshError::CommandFailed)?;
            self.tako_hello_checked
                .store(true, std::sync::atomic::Ordering::Relaxed);
            return Ok(());
        }

        Err(last_error
            .unwrap_or_else(|| SshError::CommandFailed("tako-server handshake failed".to_string())))
    }

    pub async fn tako_server_info(&self) -> SshResult<ServerRuntimeInfo> {
        self.tako_server_info_allow_incompatible(false).await
    }

    pub async fn tako_server_info_allow_incompatible(
        &self,
        allow_incompatible: bool,
    ) -> SshResult<ServerRuntimeInfo> {
        let cmd = Command::ServerInfo;
        let json =
            serde_json::to_string(&cmd).map_err(|e| SshError::CommandFailed(e.to_string()))?;
        let response_str = self
            .tako_command_allow_incompatible(&json, allow_incompatible)
            .await?;
        parse_ok_data_response(response_str)
    }

    pub async fn tako_enter_upgrading_allow_incompatible(
        &self,
        owner: &str,
        allow_incompatible: bool,
    ) -> SshResult<()> {
        let cmd = Command::EnterUpgrading {
            owner: owner.to_string(),
        };
        let json =
            serde_json::to_string(&cmd).map_err(|e| SshError::CommandFailed(e.to_string()))?;
        let response_str = self
            .tako_command_allow_incompatible(&json, allow_incompatible)
            .await?;
        parse_ok_unit_response(response_str)
    }

    pub async fn tako_exit_upgrading_allow_incompatible(
        &self,
        owner: &str,
        allow_incompatible: bool,
    ) -> SshResult<()> {
        let cmd = Command::ExitUpgrading {
            owner: owner.to_string(),
        };
        let json =
            serde_json::to_string(&cmd).map_err(|e| SshError::CommandFailed(e.to_string()))?;
        let response_str = self
            .tako_command_allow_incompatible(&json, allow_incompatible)
            .await?;
        parse_ok_unit_response(response_str)
    }

    pub fn clear_tako_hello_cache(&mut self) {
        self.tako_hello_checked
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

fn parse_ok_unit_response(response_str: String) -> SshResult<()> {
    let response: Response =
        serde_json::from_str(&response_str).map_err(|e| SshError::CommandFailed(e.to_string()))?;
    match response {
        Response::Ok { .. } => Ok(()),
        Response::Error { message, .. } => Err(SshError::CommandFailed(message)),
    }
}

fn parse_ok_data_response<T: serde::de::DeserializeOwned>(response_str: String) -> SshResult<T> {
    let response: Response =
        serde_json::from_str(&response_str).map_err(|e| SshError::CommandFailed(e.to_string()))?;
    match response {
        Response::Ok { data } => {
            serde_json::from_value(data).map_err(|e| SshError::CommandFailed(e.to_string()))
        }
        Response::Error { message, .. } => Err(SshError::CommandFailed(message)),
    }
}
