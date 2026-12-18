//! Select the image builder implementation for this host.
//!
//! Native `tako-builder` is the main path on Linux. Unsupported hosts (or an
//! explicit override) fall back to the existing Docker/Buildx path.
#[cfg(target_os = "linux")]
use std::process::{Command, Stdio};

fn truthy(value: &str) -> bool {
    !matches!(
        value.to_ascii_lowercase().as_str(),
        "" | "0" | "false" | "no" | "off"
    )
}

fn forced() -> Option<bool> {
    if let Ok(value) = std::env::var("TAKO_BUILDER") {
        match value.to_ascii_lowercase().as_str() {
            "docker" | "buildx" | "0" | "false" | "off" => return Some(false),
            "native" | "1" | "true" | "on" => return Some(true),
            _ => {}
        }
    }
    if let Ok(value) = std::env::var("TAKO_NATIVE_BUILDER") {
        if truthy(&value) {
            return Some(true);
        }
        return Some(false);
    }
    None
}

/// Whether the native builder replaces Docker/Buildx for production builds.
pub fn native_builder_selected() -> bool {
    if let Some(forced) = forced() {
        return forced;
    }
    cfg!(target_os = "linux") && linux_native_ready()
}

#[cfg(target_os = "linux")]
fn unshare_probe_args(is_root: bool) -> &'static [&'static str] {
    if is_root {
        &[
            "--user",
            "--map-root-user",
            "--mount",
            "--propagation",
            "private",
            "true",
        ]
    } else {
        &[
            "--map-auto",
            "--map-root-user",
            "--mount",
            "--propagation",
            "private",
            "true",
        ]
    }
}

#[cfg(target_os = "linux")]
fn linux_native_ready() -> bool {
    use std::sync::OnceLock;
    static READY: OnceLock<bool> = OnceLock::new();
    *READY.get_or_init(|| {
        let is_root = unsafe { libc::geteuid() } == 0;
        Command::new("unshare")
            .args(unshare_probe_args(is_root))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    })
}

#[cfg(not(target_os = "linux"))]
fn linux_native_ready() -> bool {
    false
}

fn host_arch() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    {
        return "amd64";
    }
    #[cfg(target_arch = "aarch64")]
    {
        return "arm64";
    }
    #[allow(unreachable_code)]
    "unknown"
}

#[cfg(target_os = "linux")]
fn binfmt_registered(arch: &str) -> bool {
    let names: &[&str] = match arch {
        "amd64" | "x86_64" => &["qemu-x86_64", "qemu-x86_64-static"],
        "arm64" | "aarch64" => &["qemu-aarch64", "qemu-aarch64-static"],
        "arm" | "arm/v7" => &["qemu-arm", "qemu-arm-static"],
        "386" | "i386" => &["qemu-i386", "qemu-i386-static"],
        "riscv64" => &["qemu-riscv64", "qemu-riscv64-static"],
        _ => return false,
    };
    names.iter().any(|name| {
        std::fs::read_to_string(format!("/proc/sys/fs/binfmt_misc/{name}"))
            .is_ok_and(|text| text.lines().next() == Some("enabled"))
    })
}

#[cfg(not(target_os = "linux"))]
fn binfmt_registered(_arch: &str) -> bool {
    false
}

/// Whether the selected native builder can execute RUN steps for this
/// platform. Foreign architectures require registered binfmt_misc emulation.
pub fn native_builder_supports_platform(platform: &str) -> bool {
    if !native_builder_selected() {
        return false;
    }
    let Some(arch) = platform.split('/').nth(1) else {
        return false;
    };
    if arch.is_empty() || arch == host_arch() {
        return true;
    }
    binfmt_registered(arch)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(target_os = "linux"))]
    use std::process::{Command, Stdio};

    #[cfg(target_os = "linux")]
    #[test]
    fn probes_user_namespaces_differently_for_root_and_rootless() {
        assert!(unshare_probe_args(true).contains(&"--user"));
        assert!(unshare_probe_args(false).contains(&"--map-auto"));
    }

    #[test]
    fn recognizes_truthy_falsey_and_overrides() {
        assert!(truthy("1"));
        assert!(truthy("true"));
        assert!(truthy("native"));
        assert!(!truthy(""));
        assert!(!truthy("0"));
        assert!(!truthy("false"));
        assert!(!truthy("off"));
        let _ = Command::new("unshare")
            .arg("--help")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
    }
}
