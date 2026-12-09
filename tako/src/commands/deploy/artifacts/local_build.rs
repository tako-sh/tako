use std::path::{Path, PathBuf};

use crate::config::{BuildConfig, BuildStage};
use crate::output;

use super::super::format::format_stage_label;

/// Resolve the stage list to execute for a target build.
///
/// Precedence (first non-empty wins):
///   1. config `[[build_stages]]`
///   2. config `[build]` (normalized to a single-element stage list)
///   3. runtime default
pub(super) fn resolve_build_stages(
    build_config: &BuildConfig,
    config_stages: &[BuildStage],
    runtime_default: Option<&str>,
) -> Vec<BuildStage> {
    if !config_stages.is_empty() {
        return config_stages.to_vec();
    }

    let run = build_config
        .run
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let install = build_config
        .install
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let runtime_default = runtime_default.map(str::trim).filter(|s| !s.is_empty());
    if run.is_some() || install.is_some() {
        return vec![BuildStage {
            name: None,
            cwd: build_config.cwd.clone(),
            install: install.map(str::to_owned),
            run: run.or(runtime_default).unwrap_or("true").to_string(),
            exclude: Vec::new(),
        }];
    }

    if let Some(run) = runtime_default {
        return vec![BuildStage {
            name: Some("default".to_string()),
            cwd: None,
            install: None,
            run: run.to_string(),
            exclude: Vec::new(),
        }];
    }

    Vec::new()
}

pub(super) fn run_local_build(
    workspace: &Path,
    original_source_root: &Path,
    original_app_dir: &Path,
    stages: &[BuildStage],
    extra_envs: &[(&str, &str)],
    mut prepare: impl FnMut() -> Result<(), String>,
) -> Result<(), String> {
    if !workspace.is_dir() {
        return Err(format!(
            "App directory '{}' does not exist inside build workspace",
            workspace.display()
        ));
    }

    if stages.is_empty() {
        return prepare();
    }

    let app_dir_value = workspace.to_string_lossy().to_string();

    let run_shell =
        |cwd: &Path, command: &str, phase: &str, stage_label: &str| -> Result<(), String> {
            let mut cmd = std::process::Command::new("sh");
            cmd.args(["-c", command])
                .current_dir(cwd)
                .env("TAKO_APP_DIR", &app_dir_value);
            for (key, value) in extra_envs {
                cmd.env(key, value);
            }
            let output = cmd
                .stdin(std::process::Stdio::null())
                .output()
                .map_err(|e| format!("Failed to run local {stage_label} {phase} command: {e}"))?;
            if output.status.success() {
                return Ok(());
            }
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let detail = if stderr.is_empty() { stdout } else { stderr };
            Err(format!("{stage_label} {phase} command failed: {detail}"))
        };

    let mut needs_prepare = true;
    for (index, stage) in stages.iter().enumerate() {
        let stage_label = format_stage_label(index + 1, stage.name.as_deref());
        let stage_cwd = resolve_stage_working_dir_for_local_build(
            original_source_root,
            original_app_dir,
            workspace,
            stage.cwd.as_deref(),
            &stage_label,
        )?;
        if let Some(install) = stage
            .install
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let _t = output::timed(&format!("{stage_label} install: {install}"));
            run_shell(&stage_cwd, install, "install", &stage_label)?;
            needs_prepare = true;
        }
        if needs_prepare {
            prepare()?;
            needs_prepare = false;
        }
        let run_command = stage.run.trim();
        if run_command.is_empty() {
            return Err(format!("{stage_label} run command is empty"));
        }
        let _t = output::timed(&format!("{stage_label}: {run_command}"));
        run_shell(&stage_cwd, run_command, "run", &stage_label)?;
        drop(_t);
    }

    Ok(())
}

#[cfg(test)]
pub(super) fn summarize_build_stages(custom_stages: &[BuildStage]) -> Vec<String> {
    let mut labels = Vec::new();
    for (stage_number, stage) in custom_stages.iter().enumerate() {
        let stage_number = stage_number + 1;
        labels.push(format_stage_label(stage_number, stage.name.as_deref()));
    }
    labels
}

fn resolve_stage_working_dir_for_local_build(
    original_source_root: &Path,
    original_app_dir: &Path,
    workspace: &Path,
    working_dir: Option<&str>,
    stage_label: &str,
) -> Result<PathBuf, String> {
    let Some(working_dir) = working_dir.map(str::trim).filter(|value| !value.is_empty()) else {
        let relative_app = original_app_dir
            .strip_prefix(original_source_root)
            .unwrap_or(Path::new(""));
        return Ok(workspace.join(relative_app));
    };

    let relative_app = original_app_dir
        .strip_prefix(original_source_root)
        .unwrap_or(Path::new(""));
    let full_relative = relative_app.join(working_dir);
    let mut depth: i32 = 0;
    for component in full_relative.components() {
        match component {
            std::path::Component::ParentDir => depth -= 1,
            std::path::Component::Normal(_) => depth += 1,
            _ => {}
        }
        if depth < 0 {
            return Err(format!(
                "{stage_label} working directory '{working_dir}' must not escape the project root",
            ));
        }
    }

    let resolved = original_app_dir.join(working_dir);
    if !resolved.is_dir() {
        return Err(format!(
            "{stage_label} working directory '{working_dir}' not found",
        ));
    }

    let canonical = resolved
        .canonicalize()
        .map_err(|_| format!("{stage_label} working directory '{working_dir}' not found"))?;
    let canonical_root = original_source_root.canonicalize().map_err(|e| {
        format!(
            "Failed to resolve source root '{}': {e}",
            original_source_root.display()
        )
    })?;
    let relative = canonical.strip_prefix(&canonical_root).map_err(|_| {
        format!("{stage_label} working directory '{working_dir}' must stay under the project root")
    })?;
    Ok(workspace.join(relative))
}
