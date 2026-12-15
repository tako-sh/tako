use std::path::Path;
use std::sync::Arc;

use russh::keys::{Error as KeyError, PrivateKeyWithHashAlg, load_secret_key};

use super::*;

impl SshClient {
    pub(super) async fn authenticate(&self, handle: &mut Handle<SshHandler>) -> SshResult<()> {
        // An explicit key is used exclusively — no default-key or agent fallback,
        // so a misconfigured key surfaces instead of silently authenticating.
        if let Some(key_path) = self.config.key_path.as_deref() {
            return match self.try_key_auth(handle, key_path).await? {
                true => Ok(()),
                false => Err(SshError::Authentication(format!(
                    "SSH key {} was not accepted by the server",
                    key_path.display()
                ))),
            };
        }

        let keys_dir = self.config.keys_directory();

        let mut last_error = None;
        let mut found_any_key_file = false;

        for key_name in crate::ssh::DEFAULT_KEY_NAMES {
            let key_path = keys_dir.join(key_name);

            if !key_path.exists() {
                continue;
            }

            found_any_key_file = true;

            match self.try_key_auth(handle, &key_path).await {
                Ok(true) => return Ok(()),
                Ok(false) => {
                    tracing::trace!("Key not accepted ({key_name})");
                }
                Err(e) => {
                    tracing::trace!("Key auth failed ({key_name}): {e}");
                    last_error = Some(e);
                }
            }
        }

        match self.try_agent_auth(handle).await {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(e) => last_error = Some(e),
        }

        if found_any_key_file {
            Err(last_error.unwrap_or_else(|| {
                SshError::Authentication("No SSH keys were accepted by the server".to_string())
            }))
        } else {
            Err(last_error.unwrap_or(SshError::NoKeysFound(keys_dir)))
        }
    }

    async fn try_agent_auth(&self, handle: &mut Handle<SshHandler>) -> SshResult<bool> {
        #[cfg(unix)]
        {
            use russh::keys::agent::client::AgentClient;

            let mut agent = match AgentClient::connect_env().await {
                Ok(agent) => agent,
                Err(_) => return Ok(false),
            };

            let keys = agent.request_identities().await.map_err(|e| {
                SshError::Authentication(format!("ssh-agent identities failed: {e}"))
            })?;

            for identity in keys {
                let public_key = identity.public_key().into_owned();
                if !crate::ssh::supports_agent_key(&public_key.algorithm()) {
                    continue;
                }
                match handle
                    .authenticate_publickey_with(
                        self.config.user.as_str(),
                        public_key,
                        None,
                        &mut agent,
                    )
                    .await
                {
                    Ok(result) if result.success() => return Ok(true),
                    Ok(_) => continue,
                    Err(e) => {
                        return Err(SshError::Authentication(format!(
                            "ssh-agent authentication failed: {e}"
                        )));
                    }
                }
            }

            Ok(false)
        }

        #[cfg(not(unix))]
        {
            let _ = handle;
            Ok(false)
        }
    }

    async fn try_key_auth(
        &self,
        handle: &mut Handle<SshHandler>,
        key_path: &Path,
    ) -> SshResult<bool> {
        let key = match load_secret_key(key_path, None) {
            Ok(k) => k,
            Err(KeyError::KeyIsEncrypted) => match self
                .config
                .key_passphrase
                .clone()
                .or_else(|| crate::ssh::key_passphrase_for_path(key_path))
            {
                Some(pass) => {
                    load_secret_key(key_path, Some(&pass)).map_err(|e| SshError::KeyLoad {
                        path: key_path.to_path_buf(),
                        reason: e.to_string(),
                    })?
                }
                None => {
                    return Err(SshError::KeyLoad {
                        path: key_path.to_path_buf(),
                        reason: KeyError::KeyIsEncrypted.to_string(),
                    });
                }
            },
            Err(e) => {
                return Err(SshError::KeyLoad {
                    path: key_path.to_path_buf(),
                    reason: format!("{e}. Use an authorized Ed25519 or ECDSA key"),
                });
            }
        };

        if !crate::ssh::supports_file_key(&key.algorithm()) {
            return Err(SshError::KeyLoad {
                path: key_path.to_path_buf(),
                reason: format!(
                    "unsupported SSH key {}. Use an authorized Ed25519 or ECDSA key",
                    key.algorithm()
                ),
            });
        }

        let auth_result = handle
            .authenticate_publickey(
                self.config.user.as_str(),
                PrivateKeyWithHashAlg::new(Arc::new(key), None),
            )
            .await
            .map_err(|e| SshError::Authentication(e.to_string()))?;

        Ok(auth_result.success())
    }
}
