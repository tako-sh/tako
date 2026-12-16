//! Resolve tool versions once during init. Builds only read the saved selection.
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::build::BuildAdapter;
use crate::config::{TakoToml, valid_runtime_version};

pub(super) fn runtime_spec(
    project: &Path,
    adapter: BuildAdapter,
    existing: Option<&TakoToml>,
) -> Option<String> {
    let fallback = adapter.stable_version()?;
    let version = existing
        .filter(|cfg| cfg.runtime.as_deref() == Some(adapter.id()))
        .and_then(|cfg| cfg.runtime_version_pin.clone())
        .or_else(|| local_version(project, adapter))
        .unwrap_or_else(|| fallback.to_owned());
    Some(format!("{}@{version}", adapter.id()))
}

fn local_version(project: &Path, adapter: BuildAdapter) -> Option<String> {
    let (tool, flag) = match adapter {
        BuildAdapter::Go => ("go", "version"),
        BuildAdapter::Rust => ("rustc", "--version"),
        BuildAdapter::Bun | BuildAdapter::Node => (adapter.id(), "--version"),
        BuildAdapter::Unknown => return None,
    };
    // A shell with mise activated can put an absolute tool directory on
    // PATH for the caller's project. Ask mise in the selected project first.
    let deadline = Instant::now() + Duration::from_secs(3);
    let executable = probe(project, Path::new("mise"), &["which", tool], deadline)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| tool.into());
    let output = probe(project, &executable, &[flag], deadline)?;
    parse_version(adapter, &output).map(str::to_owned)
}

fn parse_version(adapter: BuildAdapter, output: &str) -> Option<&str> {
    let version = match adapter {
        BuildAdapter::Node => output.strip_prefix('v').unwrap_or(output),
        BuildAdapter::Bun => output,
        BuildAdapter::Rust => output.strip_prefix("rustc ")?.split_whitespace().next()?,
        BuildAdapter::Go => output
            .strip_prefix("go version go")?
            .split_whitespace()
            .next()?,
        BuildAdapter::Unknown => return None,
    };
    valid_runtime_version(version).then_some(version)
}

fn probe(project: &Path, tool: &Path, args: &[&str], deadline: Instant) -> Option<String> {
    let mut child = Command::new(tool)
        .current_dir(project)
        .env("PWD", project)
        .env("MISE_AUTO_INSTALL", "false")
        .env("RUSTUP_AUTO_INSTALL", "0")
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let output = child.wait_with_output().ok()?;
    Some(String::from_utf8(output.stdout).ok()?.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stable_version_outputs_only() {
        for (adapter, output, expected) in [
            (BuildAdapter::Bun, "1.4.5", "1.4.5"),
            (BuildAdapter::Node, "v24.19.0", "24.19.0"),
            (
                BuildAdapter::Go,
                "go version go1.27.4 darwin/arm64",
                "1.27.4",
            ),
            (
                BuildAdapter::Rust,
                "rustc 1.100.0 (abc 2026-11-09)",
                "1.100.0",
            ),
        ] {
            assert_eq!(parse_version(adapter, output), Some(expected));
        }
        assert!(parse_version(BuildAdapter::Bun, "1.4.5\nFROM bad").is_none());
        assert!(parse_version(BuildAdapter::Rust, "rustc 1.101.0-nightly (abc)").is_none());
    }

    #[test]
    fn keeps_an_existing_pin_for_the_same_runtime() {
        let existing = TakoToml::parse("runtime = 'node@22'").unwrap();
        assert_eq!(
            runtime_spec(Path::new("."), BuildAdapter::Node, Some(&existing)).as_deref(),
            Some("node@22")
        );
        assert!(runtime_spec(Path::new("."), BuildAdapter::Unknown, Some(&existing)).is_none());
    }
}
