use russh::ChannelMsg;

use super::super::error::{SshError, SshResult};
use super::{CommandOutput, SshClient};

impl SshClient {
    pub(crate) async fn rollout_lock(&self) -> SshResult<russh::Channel<russh::client::Msg>> {
        let mut channel = self
            .handle
            .as_ref()
            .ok_or(SshError::NotConnected)?
            .channel_open_session()
            .await
            .map_err(|e| SshError::Channel(e.to_string()))?;
        // Use a stable directory inode independent of the installed release.
        channel
            .exec(
                true,
                "exec 9</etc/tako && flock -n 9 && printf 1 && cat >/dev/null",
            )
            .await
            .map_err(|e| SshError::CommandFailed(e.to_string()))?;
        while let Some(msg) = channel.wait().await {
            match msg {
                ChannelMsg::Data { data } if data.as_ref() == b"1" => return Ok(channel),
                ChannelMsg::Success => (),
                _ => break,
            }
        }
        Err(SshError::CommandFailed(
            "Could not acquire the network rollout lock".into(),
        ))
    }

    /// Execute a command on the remote server
    pub async fn exec(&self, command: &str) -> SshResult<CommandOutput> {
        self.exec_with_stdin(command, &[]).await
    }

    /// Execute a command on the remote server while providing stdin bytes.
    pub(super) async fn exec_with_stdin(
        &self,
        command: &str,
        stdin: &[u8],
    ) -> SshResult<CommandOutput> {
        let handle = self.handle.as_ref().ok_or(SshError::NotConnected)?;

        let mut channel = handle
            .channel_open_session()
            .await
            .map_err(|e| SshError::Channel(e.to_string()))?;

        channel
            .exec(true, command)
            .await
            .map_err(|e| SshError::CommandFailed(e.to_string()))?;

        if !stdin.is_empty() {
            channel
                .data(stdin)
                .await
                .map_err(|e| SshError::CommandFailed(e.to_string()))?;
            channel
                .eof()
                .await
                .map_err(|e| SshError::CommandFailed(e.to_string()))?;
        }

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut exit_code = 0u32;
        let mut got_exit_status = false;

        loop {
            match channel.wait().await {
                Some(ChannelMsg::Data { data }) => {
                    stdout.extend_from_slice(&data);
                }
                Some(ChannelMsg::ExtendedData { data, ext: 1 }) => {
                    stderr.extend_from_slice(&data);
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => {
                    exit_code = exit_status;
                    got_exit_status = true;
                }
                Some(ChannelMsg::Eof) => {}
                None => break,
                _ => {}
            }
        }

        if !got_exit_status {
            exit_code = 255;
        }

        Ok(CommandOutput {
            exit_code,
            stdout: String::from_utf8_lossy(&stdout).to_string(),
            stderr: String::from_utf8_lossy(&stderr).to_string(),
        })
    }

    /// Execute a command and return error if it fails
    pub async fn exec_checked(&self, command: &str) -> SshResult<CommandOutput> {
        self.exec_checked_with_stdin(command, &[]).await
    }

    pub(super) async fn exec_checked_with_stdin(
        &self,
        command: &str,
        stdin: &[u8],
    ) -> SshResult<CommandOutput> {
        let output = self.exec_with_stdin(command, stdin).await?;

        if !output.success() {
            return Err(SshError::NonZeroExit {
                code: output.exit_code,
                stderr: output.stderr.clone(),
            });
        }

        Ok(output)
    }
}
