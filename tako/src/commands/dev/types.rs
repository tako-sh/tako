use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, UtcOffset};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
    Fatal,
}

impl std::fmt::Display for LogLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            LogLevel::Debug => "DEBUG",
            LogLevel::Info => "INFO",
            LogLevel::Warn => "WARN",
            LogLevel::Error => "ERROR",
            LogLevel::Fatal => "FATAL",
        };
        f.pad(s)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ScopedLog {
    pub timestamp: String,
    pub level: LogLevel,
    pub scope: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fields: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// Wire format: SDK emits `{ts: <unix-millis>, level: <lowercase>, scope, msg, fields?}`.
/// Tako-internal lines may set `kind` (e.g. `"restarted"`, `"lan_mode_enabled"`)
/// to mark a user-triggered action, which the renderer shows as a divider.
/// When `kind` is set, `msg` is optional — the renderer humanizes `kind` for
/// the banner label.
#[derive(Debug, Deserialize)]
struct ScopedLogSerde {
    ts: i64,
    level: LogLevel,
    scope: String,
    #[serde(default)]
    msg: String,
    #[serde(default)]
    fields: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default)]
    kind: Option<String>,
}

fn hms_timestamp(h: u8, m: u8, s: u8) -> String {
    format!("{:02}:{:02}:{:02}", h, m, s)
}

fn hms_from_unix_millis(ts: i64) -> String {
    let dt = OffsetDateTime::from_unix_timestamp_nanos((ts as i128) * 1_000_000)
        .unwrap_or_else(|_| OffsetDateTime::now_utc())
        .to_offset(local_offset());
    hms_timestamp(dt.hour(), dt.minute(), dt.second())
}

impl<'de> Deserialize<'de> for ScopedLog {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = ScopedLogSerde::deserialize(deserializer)?;
        Ok(Self {
            timestamp: hms_from_unix_millis(raw.ts),
            level: raw.level,
            scope: raw.scope,
            message: raw.msg,
            fields: raw.fields,
            kind: raw.kind,
        })
    }
}

static LOCAL_OFFSET: OnceLock<UtcOffset> = OnceLock::new();

fn local_offset() -> UtcOffset {
    *LOCAL_OFFSET.get_or_init(|| UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC))
}

impl ScopedLog {
    pub fn at(level: LogLevel, scope: impl Into<String>, message: impl Into<String>) -> Self {
        let now = OffsetDateTime::now_utc().to_offset(local_offset());
        Self {
            timestamp: hms_timestamp(now.hour(), now.minute(), now.second()),
            level,
            scope: scope.into(),
            message: message.into(),
            fields: None,
            kind: None,
        }
    }

    pub fn info(scope: impl Into<String>, message: impl Into<String>) -> Self {
        Self::at(LogLevel::Info, scope, message)
    }

    pub fn warn(scope: impl Into<String>, message: impl Into<String>) -> Self {
        Self::at(LogLevel::Warn, scope, message)
    }

    pub fn error(scope: impl Into<String>, message: impl Into<String>) -> Self {
        Self::at(LogLevel::Error, scope, message)
    }
}

#[cfg(test)]
const APP_SCOPE: &str = "app";

#[cfg(test)]
pub(super) fn app_log_scope() -> String {
    APP_SCOPE.to_string()
}

/// Events from the dev server
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum DevEvent {
    AppLaunching,
    AppStarted,
    AppReady,
    AppStopped,
    AppProcessExited(String),
    AppPid(u32),
    AppError(String),
    ClientConnected {
        is_self: bool,
        client_id: u32,
    },
    ClientDisconnected {
        client_id: u32,
    },
    LanModeChanged {
        enabled: bool,
        lan_ip: Option<String>,
        ca_url: Option<String>,
    },
    LanStarting,
    LanFailed,
    TunnelModeChanged {
        enabled: bool,
        url: Option<String>,
        expires_at: Option<u64>,
        close_reason: Option<TunnelCloseReason>,
    },
    TunnelConnectionChanged {
        connected: bool,
        url: String,
    },
    TunnelStarting,
    TunnelFailed,
    ExitWithMessage(String),
}

pub use crate::dev_server_client::TunnelCloseReason;

impl DevEvent {
    pub(super) fn from_server(
        event: crate::dev_server_client::DevServerEvent,
        config: &str,
        own_id: Option<u32>,
    ) -> Option<Self> {
        use crate::dev_server_client::DevServerEvent as Server;
        Some(match event {
            Server::AppStatusChanged {
                config_path,
                status,
                ..
            } if config_path == config => match status.as_str() {
                "stopped" => Self::ExitWithMessage("stopped by another client".into()),
                "idle" => Self::AppStopped,
                _ => return None,
            },
            Server::ClientConnected {
                config_path,
                client_id,
                ..
            } if config_path == config => Self::ClientConnected {
                is_self: Some(client_id) == own_id,
                client_id,
            },
            Server::ClientDisconnected {
                config_path,
                client_id,
                ..
            } if config_path == config => Self::ClientDisconnected { client_id },
            Server::AppLaunching { config_path, .. } if config_path == config => Self::AppLaunching,
            Server::AppStarted { config_path, .. } if config_path == config => Self::AppStarted,
            Server::AppReady { config_path, .. } if config_path == config => Self::AppReady,
            Server::AppPid {
                config_path, pid, ..
            } if config_path == config => Self::AppPid(pid),
            Server::AppProcessExited {
                config_path,
                message,
                ..
            } if config_path == config => Self::AppProcessExited(message),
            Server::AppError {
                config_path,
                message,
                ..
            } if config_path == config => Self::AppError(message),
            Server::LanModeChanged {
                enabled,
                lan_ip,
                ca_url,
            } => Self::LanModeChanged {
                enabled,
                lan_ip,
                ca_url,
            },
            Server::TunnelModeChanged {
                config_path,
                enabled,
                url,
                expires_at,
                close_reason,
                ..
            } if config_path == config => Self::TunnelModeChanged {
                enabled,
                url,
                expires_at,
                close_reason,
            },
            Server::TunnelConnectionChanged {
                config_path,
                connected,
                url,
                ..
            } if config_path == config => Self::TunnelConnectionChanged { connected, url },
            _ => return None,
        })
    }
}

impl TunnelCloseReason {
    pub(super) fn log_message(self) -> &'static str {
        match self {
            TunnelCloseReason::User => "Tunnel off: turned off by user",
            TunnelCloseReason::Timeout => "Tunnel off: session expired",
            TunnelCloseReason::Shutdown => "Tunnel off: app stopped",
            TunnelCloseReason::ConnectionClosed => "Tunnel off: connection closed",
            TunnelCloseReason::ConnectionError => "Tunnel off: connection lost",
            TunnelCloseReason::LimitExceeded => {
                "Tunnel off: active tunnel limit reached (5 per machine)"
            }
            TunnelCloseReason::Replaced => "Tunnel off: replaced by a newer tunnel session",
        }
    }

    pub(super) fn log_level(self) -> LogLevel {
        match self {
            TunnelCloseReason::ConnectionError
            | TunnelCloseReason::LimitExceeded
            | TunnelCloseReason::Replaced => LogLevel::Warn,
            TunnelCloseReason::User
            | TunnelCloseReason::Timeout
            | TunnelCloseReason::Shutdown
            | TunnelCloseReason::ConnectionClosed => LogLevel::Info,
        }
    }
}

#[cfg(test)]
fn strip_ascii_case_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() < prefix.len() {
        return None;
    }
    let (head, tail) = s.split_at(prefix.len());
    head.eq_ignore_ascii_case(prefix).then_some(tail)
}

#[cfg(test)]
fn prefixed_child_log_level_and_message(line: &str) -> Option<(LogLevel, String)> {
    let trimmed = line.trim_start();
    if trimmed.is_empty() {
        return None;
    }

    let candidates = [
        ("[TRACE]", LogLevel::Debug),
        ("[DEBUG]", LogLevel::Debug),
        ("[INFO]", LogLevel::Info),
        ("[WARN]", LogLevel::Warn),
        ("[WARNING]", LogLevel::Warn),
        ("[ERROR]", LogLevel::Error),
        ("[FATAL]", LogLevel::Fatal),
        ("TRACE", LogLevel::Debug),
        ("DEBUG", LogLevel::Debug),
        ("INFO", LogLevel::Info),
        ("WARN", LogLevel::Warn),
        ("WARNING", LogLevel::Warn),
        ("ERROR", LogLevel::Error),
        ("FATAL", LogLevel::Fatal),
    ];

    for (prefix, level) in candidates {
        let Some(rest) = strip_ascii_case_prefix(trimmed, prefix) else {
            continue;
        };

        if !prefix.starts_with('[')
            && rest
                .chars()
                .next()
                .is_some_and(|ch| !ch.is_whitespace() && ch != ':' && ch != '-' && ch != '|')
        {
            continue;
        }

        let message = rest.trim_start_matches(|ch: char| {
            ch.is_whitespace() || ch == ':' || ch == '-' || ch == '|'
        });
        let message = if message.is_empty() { trimmed } else { message };
        return Some((level.clone(), message.to_string()));
    }

    None
}

#[cfg(test)]
pub(super) fn child_log_level_and_message(
    default_level: LogLevel,
    line: &str,
) -> (LogLevel, String) {
    prefixed_child_log_level_and_message(line).unwrap_or((default_level, line.to_string()))
}

#[cfg(test)]
pub(super) fn should_drop_child_log_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return true;
    }
    let Some(rest) = trimmed.strip_prefix("$ ") else {
        return false;
    };
    rest.chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '.' || ch == '/' || ch == '@')
}

#[cfg(test)]
pub(super) fn trim_child_log_message(message: &str) -> Option<String> {
    let trimmed_end = message.trim_end();
    if trimmed_end.trim().is_empty() {
        None
    } else {
        Some(trimmed_end.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::{DevEvent, LogLevel, TunnelCloseReason};
    use crate::dev_server_client::DevServerEvent;

    #[test]
    fn server_events_are_scoped_and_only_an_attached_client_identifies_itself() {
        let event = DevServerEvent::ClientConnected {
            config_path: "app".into(),
            app_name: "example".into(),
            client_id: 42,
        };
        assert!(DevEvent::from_server(event.clone(), "other", Some(42)).is_none());
        for (id, expected) in [(None, false), (Some(42), true), (Some(7), false)] {
            assert!(matches!(
                DevEvent::from_server(event.clone(), "app", id),
                Some(DevEvent::ClientConnected { is_self, client_id: 42 }) if is_self == expected
            ));
        }
    }

    #[test]
    fn idle_is_nonterminal_and_stopped_exits() {
        let translate = |status: &str| {
            DevEvent::from_server(
                DevServerEvent::AppStatusChanged {
                    config_path: "app".into(),
                    app_name: "example".into(),
                    status: status.into(),
                },
                "app",
                None,
            )
        };
        assert!(matches!(translate("idle"), Some(DevEvent::AppStopped)));
        assert!(matches!(
            translate("stopped"),
            Some(DevEvent::ExitWithMessage(_))
        ));
        assert!(translate("running").is_none());
    }

    #[test]
    fn tunnel_close_reason_has_user_facing_log_copy() {
        assert_eq!(
            TunnelCloseReason::Timeout.log_message(),
            "Tunnel off: session expired"
        );
        assert!(matches!(
            TunnelCloseReason::Timeout.log_level(),
            LogLevel::Info
        ));
        assert_eq!(
            TunnelCloseReason::LimitExceeded.log_message(),
            "Tunnel off: active tunnel limit reached (5 per machine)"
        );
        assert!(matches!(
            TunnelCloseReason::LimitExceeded.log_level(),
            LogLevel::Warn
        ));
        assert_eq!(
            TunnelCloseReason::Replaced.log_message(),
            "Tunnel off: replaced by a newer tunnel session"
        );
    }
}
