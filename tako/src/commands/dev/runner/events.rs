use tokio::sync::{mpsc, watch};

use super::super::{
    DevEvent, ScopedLog, TunnelCloseReason, output_render::format_tunnel_block, parse_log_line,
};

pub(super) async fn spawn_dev_event_forwarder(
    config_key: String,
    event_tx: mpsc::Sender<DevEvent>,
    should_exit_tx: watch::Sender<bool>,
    log_tx: mpsc::Sender<ScopedLog>,
) {
    let mut ev_rx = match crate::dev_server_client::subscribe_events(&config_key).await {
        Ok(rx) => rx,
        Err(e) => {
            let _ = log_tx
                .send(ScopedLog::warn(
                    "tako",
                    format!("failed to subscribe to dev server events: {e}"),
                ))
                .await;
            return;
        }
    };

    tokio::spawn(async move {
        loop {
            let event = tokio::select! {
                _ = event_tx.closed() => return,
                event = ev_rx.recv() => match event {
                    Some(ev) => DevEvent::from_server(ev, &config_key, None),
                    None => Some(DevEvent::ExitWithMessage("disconnected from dev server".into())),
                },
            };
            let Some(event) = event else { continue };
            let exit = matches!(event, DevEvent::ExitWithMessage(_));
            let _ = event_tx.send(event).await;
            if exit {
                let _ = should_exit_tx.send(true);
                return;
            }
        }
    });
}

pub(super) fn spawn_log_forwarder(config_key: String, log_tx: mpsc::Sender<ScopedLog>) {
    tokio::spawn(async move {
        let Ok(mut rx) = crate::dev_server_client::subscribe_logs(&config_key, None).await else {
            return;
        };
        while let Some(entry) = rx.recv().await {
            match entry {
                crate::dev_server_client::LogStreamEntry::Entry { line, .. } => {
                    if let Some(log) = parse_log_line(&line) {
                        let _ = log_tx.send(log).await;
                    }
                }
                crate::dev_server_client::LogStreamEntry::Truncated => {
                    let _ = log_tx
                        .send(ScopedLog::info("tako", "earlier logs trimmed"))
                        .await;
                }
            }
        }
    });
}

pub(super) async fn run_non_interactive_output(
    mut log_rx: mpsc::Receiver<ScopedLog>,
    mut event_rx: mpsc::Receiver<DevEvent>,
    mut should_exit_rx: watch::Receiver<bool>,
) {
    tokio::select! {
        _ = async {
            loop {
                tokio::select! {
                    Some(log) = log_rx.recv() => {
                        emit_output_log(&log);
                    }
                    Some(event) = event_rx.recv() => {
                        if emit_output_event(event) {
                            break;
                        }
                    }
                }
            }
        } => {}
        _ = async {
            while should_exit_rx.changed().await.is_ok() {
                if *should_exit_rx.borrow() {
                    break;
                }
            }
        } => {}
    }
}

pub fn emit_output_log(log: &ScopedLog) {
    if crate::output::is_json() {
        super::super::json::emit(super::super::json::log_record(log));
    } else {
        crate::output::stream_line(&format!(
            "{} {:<5} [{}] {}",
            log.timestamp, log.level, log.scope, log.message
        ));
    }
}

pub fn emit_output_event(event: DevEvent) -> bool {
    if crate::output::is_json() {
        if let Some(record) = super::super::json::event_record(&event) {
            super::super::json::emit(record);
        }
        return matches!(event, DevEvent::ExitWithMessage(_));
    }
    handle_non_interactive_event(event)
}

fn handle_non_interactive_event(event: DevEvent) -> bool {
    match event {
        DevEvent::AppStarted => {}
        DevEvent::AppReady => {
            crate::output::stream_line("App started");
        }
        DevEvent::AppLaunching => {
            crate::output::stream_line("Starting app…");
        }
        DevEvent::AppStopped => {
            crate::output::stream_line("○ App stopped (idle)");
        }
        DevEvent::AppPid(pid) => {
            crate::output::stream_line(&format!("App pid {}", pid));
        }
        DevEvent::AppProcessExited(_) => {}
        // App errors are rendered once through the log stream.
        DevEvent::AppError(_) => {}
        DevEvent::ClientConnected { is_self, client_id } => {
            if !is_self {
                crate::output::stream_line(&format!("Client {} connected", client_id));
            }
        }
        DevEvent::ClientDisconnected { client_id } => {
            crate::output::stream_line(&format!("Client {} disconnected", client_id));
        }
        DevEvent::LanModeChanged {
            enabled, lan_ip, ..
        } => {
            if enabled {
                if let Some(ip) = lan_ip {
                    crate::output::stream_line(&format!("LAN mode enabled — {}", ip));
                }
            } else {
                crate::output::stream_line("LAN mode disabled");
            }
        }
        DevEvent::LanStarting | DevEvent::LanFailed => {}
        DevEvent::TunnelModeChanged {
            enabled,
            url,
            close_reason,
            ..
        } => {
            for line in non_interactive_tunnel_mode_lines(enabled, url.as_deref(), close_reason) {
                crate::output::stream_line(&line);
            }
        }
        DevEvent::TunnelConnectionChanged { connected, .. } => {
            if connected {
                crate::output::stream_line("Tunnel reconnected");
            } else {
                crate::output::stream_line("Tunnel reconnecting: connection lost");
            }
        }
        DevEvent::TunnelStarting | DevEvent::TunnelFailed => {}
        DevEvent::ExitWithMessage(msg) => {
            crate::output::stream_line(&msg);
            return true;
        }
    }
    false
}

fn non_interactive_tunnel_mode_lines(
    enabled: bool,
    url: Option<&str>,
    close_reason: Option<TunnelCloseReason>,
) -> Vec<String> {
    if enabled {
        url.map(format_tunnel_block).unwrap_or_default()
    } else {
        vec![
            close_reason
                .map(TunnelCloseReason::log_message)
                .unwrap_or("Tunnel off")
                .to_string(),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_interactive_tunnel_enable_prints_public_url_block() {
        let lines = non_interactive_tunnel_mode_lines(
            true,
            Some("https://bun-e2e-bhed5ab6yy.tako.website"),
            None,
        );

        let rendered = lines.join("\n");
        assert!(rendered.contains("Your app is now available on the public internet"));
        assert!(rendered.contains("https://bun-e2e-bhed5ab6yy.tako.website"));
    }

    #[test]
    fn non_interactive_tunnel_disable_prints_close_reason() {
        let lines =
            non_interactive_tunnel_mode_lines(false, None, Some(TunnelCloseReason::LimitExceeded));

        assert_eq!(
            lines,
            vec!["Tunnel off: active tunnel limit reached (5 per machine)"]
        );
    }
}
