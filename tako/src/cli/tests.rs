use super::*;
use crate::commands::credentials::CredentialCommands;
use crate::commands::secret::SecretKeyCommands;
use crate::commands::storage::{StorageCommands, StorageProviderArg};
use crate::commands::workflows::{RunStatusArg, WorkflowCommands};
use clap::{CommandFactory, Parser};

mod credentials;
mod deploy;
mod dev;
mod general;
mod secrets;
mod servers;
mod storages;
mod workflows;

#[test]
fn ssh_accepts_dry_run() {
    assert!(crate::command_policy::supports_dry_run(&["ssh"]));
}

/// Run in the regular unit suite, including on hosts without Clippy. The
/// dev terminal and the log tail own their streams for continuous updates.
#[test]
fn commands_route_output_through_the_invocation_ui() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/commands");
    let mut violations = Vec::new();
    for entry in ignore::WalkBuilder::new(&root)
        .standard_filters(false)
        .build()
    {
        let entry = entry.unwrap();
        let path = entry.path();
        if !path.is_file() || path.extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        let relative = path.strip_prefix(&root).unwrap();
        if relative
            .iter()
            .any(|part| part == "tests" || part == "tests.rs")
        {
            continue;
        }
        let source = std::fs::read_to_string(path).unwrap();
        for (index, line) in source.lines().enumerate() {
            let line = line.trim();
            if line.starts_with("//") {
                continue;
            }
            let direct_print = ["print!", "println!", "dbg!"]
                .iter()
                .any(|token| line.contains(token));
            let stream = (line.contains("io::stdout()") || line.contains("io::stderr()"))
                && !line.contains(".is_terminal()")
                && !matches!(relative.to_str(), Some("dev/output.rs" | "logs.rs"))
                && !line.contains("Stdio::from(std::io::stderr())");
            if direct_print || stream {
                violations.push(format!("{}:{} {line}", relative.display(), index + 1));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "Use Ui or output helpers:\n{}",
        violations.join("\n")
    );
}
