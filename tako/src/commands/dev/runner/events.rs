use crate::context::Ui;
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

/// Attaching to an existing app should not replay startup messages.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::commands::dev) enum DevStream {
    Launch,
    Attach,
}

pub(in crate::commands::dev) async fn run_non_interactive_output(
    ui: Ui,
    stream: DevStream,
    mut log_rx: mpsc::Receiver<ScopedLog>,
    mut event_rx: mpsc::Receiver<DevEvent>,
    mut should_exit_rx: watch::Receiver<bool>,
) {
    // The daemon queues its final message and signals shutdown together.
    // Render that event before handling the stop flag, even with a busy log stream.
    loop {
        tokio::select! {
            biased;
            Some(event) = event_rx.recv() => {
                if ui.mode.json {
                    if let Some(record) = super::json::event_record(&event) {
                        super::json::emit(ui, record);
                    }
                } else {
                    render_event(stream, &event, |line| ui.stream_line(line));
                }
                if matches!(event, DevEvent::ExitWithMessage(_)) {
                    break;
                }
            }
            result = should_exit_rx.changed() => {
                if result.is_err() || *should_exit_rx.borrow() {
                    break;
                }
            }
            Some(log) = log_rx.recv() => {
                if ui.mode.json {
                    super::json::emit(ui, super::json::log_record(&log));
                } else {
                    ui.stream_line(&format!(
                        "{} {:<5} [{}] {}",
                        log.timestamp, log.level, log.scope, log.message
                    ));
                }
            }
        }
    }
}

fn render_event(stream: DevStream, event: &DevEvent, mut line: impl FnMut(&str)) {
    match event {
        DevEvent::AppReady
        | DevEvent::AppLaunching
        | DevEvent::AppPid(_)
        | DevEvent::LanModeChanged { .. }
            if stream == DevStream::Attach => {}
        DevEvent::AppStarted => {}
        DevEvent::AppReady => {
            line("App started");
        }
        DevEvent::AppLaunching => {
            line("Starting app…");
        }
        DevEvent::AppStopped => {
            line("○ App stopped (idle)");
        }
        DevEvent::AppPid(pid) => {
            line(&format!("App pid {}", pid));
        }
        DevEvent::AppProcessExited(_) => {}
        // App errors are rendered once through the log stream.
        DevEvent::AppError(_) => {}
        DevEvent::ClientConnected { is_self, client_id } => {
            if !*is_self {
                line(&format!("Client {} connected", client_id));
            }
        }
        DevEvent::ClientDisconnected { client_id } => {
            line(&format!("Client {} disconnected", client_id));
        }
        DevEvent::LanModeChanged {
            enabled, lan_ip, ..
        } => {
            if *enabled {
                if let Some(ip) = lan_ip {
                    line(&format!("LAN mode enabled — {}", ip));
                }
            } else {
                line("LAN mode disabled");
            }
        }
        DevEvent::LanStarting | DevEvent::LanFailed => {}
        DevEvent::TunnelModeChanged {
            enabled,
            url,
            close_reason,
            ..
        } => {
            for message in
                non_interactive_tunnel_mode_lines(*enabled, url.as_deref(), *close_reason)
            {
                line(&message);
            }
        }
        DevEvent::TunnelConnectionChanged { connected, .. } => {
            if *connected {
                line("Tunnel reconnected");
            } else {
                line("Tunnel reconnecting: connection lost");
            }
        }
        DevEvent::TunnelStarting | DevEvent::TunnelFailed => {}
        DevEvent::ExitWithMessage(msg) => {
            line(msg);
        }
    }
}

fn non_interactive_tunnel_mode_lines(
    enabled: bool,
    url: Option<&str>,
    close_reason: Option<TunnelCloseReason>,
) -> Vec<String> {
    if enabled {
        url.map(|url| format_tunnel_block(url, false))
            .unwrap_or_default()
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
    fn attached_stream_skips_startup_and_keeps_shutdown_messages() {
        let events = [
            DevEvent::AppLaunching,
            DevEvent::AppPid(42),
            DevEvent::AppReady,
            DevEvent::AppError("also in the log".into()),
            DevEvent::ExitWithMessage("stopped by another client".into()),
        ];
        let transcript = |stream| {
            let mut lines = Vec::new();
            for event in &events {
                render_event(stream, event, |line| lines.push(line.to_string()));
            }
            lines
        };
        assert_eq!(transcript(DevStream::Attach), ["stopped by another client"]);
        assert_eq!(
            transcript(DevStream::Launch),
            [
                "Starting app…",
                "App pid 42",
                "App started",
                "stopped by another client"
            ]
        );
    }

    #[test]
    fn non_interactive_tunnel_enable_prints_public_url_block() {
        let lines = non_interactive_tunnel_mode_lines(
            true,
            Some("https://bun-e2e-bhed5ab6yy.tako.website"),
            None,
        );

        let rendered = lines.join("\n");
        assert!(!rendered.contains('\x1b'));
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
