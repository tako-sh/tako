//! Executable commands carried by a native release archive.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NativeTarget {
    #[serde(rename = "linux-x86_64-glibc")]
    LinuxX86_64Glibc,
    #[serde(rename = "linux-aarch64-glibc")]
    LinuxAarch64Glibc,
}

impl NativeTarget {
    pub fn from_linux(arch: &str, libc: &str) -> Option<Self> {
        match (arch, libc) {
            ("x86_64", "glibc") => Some(Self::LinuxX86_64Glibc),
            ("aarch64", "glibc") => Some(Self::LinuxAarch64Glibc),
            _ => None,
        }
    }

    pub fn host() -> Option<Self> {
        if cfg!(all(target_os = "linux", target_env = "gnu")) {
            Self::from_linux(std::env::consts::ARCH, "glibc")
        } else {
            None
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::LinuxX86_64Glibc => "linux-x86_64-glibc",
            Self::LinuxAarch64Glibc => "linux-aarch64-glibc",
        }
    }

    pub fn bun_target(self) -> &'static str {
        match self {
            Self::LinuxX86_64Glibc => "bun-linux-x64-baseline",
            Self::LinuxAarch64Glibc => "bun-linux-arm64",
        }
    }

    fn elf_machine(self) -> u16 {
        match self {
            Self::LinuxX86_64Glibc => 62,
            Self::LinuxAarch64Glibc => 183,
        }
    }

    fn interpreter(self) -> &'static str {
        match self {
            Self::LinuxX86_64Glibc => "/lib64/ld-linux-x86-64.so.2",
            Self::LinuxAarch64Glibc => "/lib/ld-linux-aarch64.so.1",
        }
    }
}

pub const TAKO_RELEASE_ROLE: &str = "TAKO_RELEASE_ROLE";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeCommand {
    /// Path from the release root to an executable file.
    pub executable: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeWorker {
    pub command: NativeCommand,
    pub workers: u32,
    pub concurrency: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeRelease {
    pub target: NativeTarget,
    pub http: NativeCommand,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bun_version: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub workers: BTreeMap<String, NativeWorker>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub server_workers: BTreeMap<String, BTreeMap<String, NativeWorker>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook: Option<NativeCommand>,
}

impl NativeRelease {
    pub fn workers_for_server(&self, server: Option<&str>) -> &BTreeMap<String, NativeWorker> {
        server
            .and_then(|server| self.server_workers.get(server))
            .unwrap_or(&self.workers)
    }

    pub fn validate(&self, root: &Path) -> Result<(), String> {
        self.http
            .resolve(root, self.target)
            .map_err(|e| format!("HTTP executable: {e}"))?;
        for (group, worker) in self
            .workers
            .iter()
            .chain(self.server_workers.values().flatten())
        {
            if group.is_empty() || group.contains('\0') || worker.concurrency == 0 {
                return Err(format!("Invalid native workflow group '{group}'"));
            }
            worker
                .command
                .resolve(root, self.target)
                .map_err(|e| format!("Workflow group '{group}' executable: {e}"))?;
        }
        if let Some(hook) = &self.hook {
            hook.resolve(root, self.target)
                .map_err(|e| format!("Release hook executable: {e}"))?;
        }
        Ok(())
    }
}

impl NativeCommand {
    pub fn resolve(&self, root: &Path, target: NativeTarget) -> Result<Vec<String>, String> {
        if self.args.iter().any(|arg| arg.contains('\0')) {
            return Err("Native command arguments must not contain NUL".into());
        }
        let resolved = resolve_release_path(root, &self.executable)?;
        validate_executable(&resolved, target)?;
        let program = resolved.to_str().ok_or("Executable path must be UTF-8")?;
        Ok(std::iter::once(program.to_owned())
            .chain(self.args.iter().cloned())
            .collect())
    }
}

pub fn resolve_release_path(root: &Path, relative: &str) -> Result<PathBuf, String> {
    let path = Path::new(relative);
    if path
        .components()
        .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
    {
        return Err(format!(
            "'{relative}' must be relative to the release root and cannot contain '..'"
        ));
    }
    let root = root
        .canonicalize()
        .map_err(|e| format!("Invalid release root: {e}"))?;
    let resolved = root
        .join(path)
        .canonicalize()
        .map_err(|e| format!("Cannot resolve '{relative}' in release: {e}"))?;
    if !resolved.starts_with(&root) {
        return Err(format!("'{relative}' escapes the release directory"));
    }
    Ok(resolved)
}

pub fn validate_executable(path: &Path, target: NativeTarget) -> Result<(), String> {
    let check = || -> Result<(), String> {
        let metadata = path.metadata().map_err(|e| e.to_string())?;
        if !metadata.is_file() {
            return Err("expected a regular file".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o111 == 0 {
                return Err("file has no executable permission bits".into());
            }
        }
        let mut file = File::open(path).map_err(|e| e.to_string())?;
        validate_elf(&mut file, metadata.len(), target)
    };
    check().map_err(|error| format!("{}: {error}", path.display()))
}

fn validate_elf(file: &mut File, len: u64, target: NativeTarget) -> Result<(), String> {
    let mut header = [0u8; 64];
    file.read_exact(&mut header).map_err(
        |_| "expected a 64-bit Linux ELF executable, scripts require a host interpreter",
    )?;
    if header[..7] != *b"\x7fELF\x02\x01\x01" || !matches!(header[7], 0 | 3) {
        return Err(
            "expected a 64-bit Linux ELF executable, scripts require a host interpreter".into(),
        );
    }
    let u16_at = |offset| u16::from_le_bytes(header[offset..offset + 2].try_into().unwrap());
    let u64_at = |offset| u64::from_le_bytes(header[offset..offset + 8].try_into().unwrap());
    if !matches!(u16_at(16), 2 | 3) || u64_at(24) == 0 || u16_at(18) != target.elf_machine() {
        return Err(format!("ELF is incompatible with {}", target.label()));
    }
    let start = u64_at(32);
    let entry_size = u64::from(u16_at(54));
    let count = u64::from(u16_at(56));
    if start < 64
        || entry_size != 56
        || count == 0
        || count == 65535
        || start
            .checked_add(entry_size * count)
            .is_none_or(|end| end > len)
    {
        return Err("invalid ELF program headers".into());
    }

    let mut loadable = false;
    let mut segment = [0u8; 56];
    for index in 0..count {
        file.seek(SeekFrom::Start(start + entry_size * index))
            .and_then(|_| file.read_exact(&mut segment))
            .map_err(|error| error.to_string())?;
        let segment_type = u32::from_le_bytes(segment[..4].try_into().unwrap());
        if segment_type == 1 {
            loadable = true;
        }
        if segment_type == 3 {
            let offset = u64::from_le_bytes(segment[8..16].try_into().unwrap());
            let size = u64::from_le_bytes(segment[32..40].try_into().unwrap());
            let expected = target.interpreter().as_bytes();
            if size != expected.len() as u64 + 1 {
                return Err(format!("ELF must use the {} loader", target.label()));
            }
            let mut interp = vec![0; size as usize];
            file.seek(SeekFrom::Start(offset))
                .and_then(|_| file.read_exact(&mut interp))
                .map_err(|error| error.to_string())?;
            if interp.last() != Some(&0) || &interp[..interp.len() - 1] != expected {
                return Err(format!("ELF must use the {} loader", target.label()));
            }
        }
    }
    if !loadable {
        return Err("ELF has no loadable program segment".into());
    }
    Ok(())
}
