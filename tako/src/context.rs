//! Command-scoped options and progress reporting. The binary owns terminal
//! detection and tracing. The UI library owns rendering and mode selection.
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};

use tako_ui::{OutputMode, mode::Progress};

use crate::cli::Cli;
use crate::command_policy::{CommandPolicy, InteractivePolicy, StdioMode};

/// Process streams are locked only while writing a record. Task displays
/// choose their reporter once, before the workers start.
#[derive(Clone, Copy, Debug, Default)]
pub struct Ui {
    pub mode: OutputMode,
}

impl Ui {
    pub fn stdout(self) -> tako_ui::Printer<io::StdoutLock<'static>> {
        tako_ui::Printer::new(io::stdout().lock())
    }

    pub fn stderr(self) -> tako_ui::Printer<io::StderrLock<'static>> {
        tako_ui::Printer::new(io::stderr().lock())
    }

    pub fn line(self, text: &str) {
        if self.mode.is_pretty() {
            self.diagnostic(text);
        }
    }

    pub fn blank_line(self) {
        self.line("");
    }

    pub fn diagnostic(self, text: &str) {
        crate::output::emit(text);
    }

    pub fn data_line(self, text: &str) -> Result<(), Box<dyn std::error::Error>> {
        self.stdout().line(text)?;
        Ok(())
    }

    pub fn stream_line(self, text: &str) {
        if self.mode.json || self.mode.protocol {
            self.diagnostic(text);
        } else {
            let _ = self.stdout().line(text);
        }
    }

    pub fn stream_blank_line(self) {
        self.stream_line("");
    }

    pub fn json_result(&self, value: serde_json::Value) -> Result<(), Box<dyn std::error::Error>> {
        if self.mode.protocol {
            return Err("Protocol stdout is reserved for MCP messages".into());
        }
        self.stdout().json(&value)?;
        Ok(())
    }

    pub fn json_success(&self, command: &str) -> Result<(), Box<dyn std::error::Error>> {
        self.json_result(serde_json::json!({"ok": true, "command": command}))
    }

    pub fn json_error(&self, message: &str) -> Result<(), Box<dyn std::error::Error>> {
        self.json_result(serde_json::json!({"ok": false, "error": {"message": message}}))
    }
}

pub struct Ctx {
    pub ui: Ui,
    pub policy: Option<&'static CommandPolicy>,
    config: Option<PathBuf>,
}

impl Ctx {
    pub fn new(cli: &Cli, policy: Option<&'static CommandPolicy>) -> Self {
        let mut mode = OutputMode {
            verbose: cli.verbose,
            ci: cli.ci,
            json: cli.json,
            dry_run: cli.dry_run,
            protocol: policy.is_some_and(|p| p.stdio == StdioMode::Protocol),
            ..Default::default()
        };
        if !mode.non_interactive() {
            mode.color = io::stderr().is_terminal();
            mode.interactive = mode.color
                && io::stdin().is_terminal()
                && policy.is_none_or(|p| p.interactive == InteractivePolicy::Allowed);
        }
        Self {
            ui: Ui { mode },
            config: cli.project_file.clone(),
            policy,
        }
    }

    /// Commands with a generic success result describe the planned actions
    /// instead when previewed. A failed preview never emits a partial result.
    pub fn preview(
        &self,
        actions: impl IntoIterator<Item = String>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let actions: Vec<_> = actions.into_iter().collect();
        for action in &actions {
            crate::output::dry_run_skip(action);
        }
        if self.is_json() {
            let command = self.policy.ok_or("Missing command policy")?.path.join(" ");
            self.ui.json_result(serde_json::json!({
                "ok": true, "command": command, "dry_run": true, "actions": actions,
            }))?;
        }
        Ok(())
    }

    pub fn config(&self) -> Option<&Path> {
        self.config.as_deref()
    }

    pub fn is_json(&self) -> bool {
        self.ui.mode.json
    }

    pub fn is_dry_run(&self) -> bool {
        self.ui.mode.dry_run
    }

    pub fn is_pretty_interactive(&self) -> bool {
        self.ui.mode.progress() == Progress::Live
    }

    pub fn uses_task_tree(&self) -> bool {
        self.ui.mode.progress() != Progress::Silent
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, FromArgMatches};

    #[test]
    fn progress_respects_protocol_and_explicit_logging_flags() {
        for (args, expected) in [
            (vec!["status", "--json"], Progress::Silent),
            (vec!["status", "--json", "--ci"], Progress::Trace),
            (vec!["status", "--verbose"], Progress::Trace),
            (vec!["mcp", "--verbose"], Progress::Silent),
            (vec!["mcp", "--json"], Progress::Silent),
        ] {
            let matches = Cli::command().get_matches_from(std::iter::once("tako").chain(args));
            let cli = Cli::from_arg_matches(&matches).unwrap();
            let policy = crate::command_policy::resolve(&matches, cli.version);
            let ctx = Ctx::new(&cli, policy);
            assert_eq!(ctx.ui.mode.progress(), expected);
            assert!(!ctx.is_pretty_interactive());
        }
    }
}
