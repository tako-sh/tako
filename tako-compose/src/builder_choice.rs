//! Select the image builder for all target platforms before starting a build.
use std::ffi::OsStr;
#[cfg(target_os = "linux")]
use std::process::{Command, Stdio};

use tako_builder::{BuildError, Platform};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuilderChoice {
    Docker,
    Native,
    AutoNative,
}

impl BuilderChoice {
    pub fn select<'a>(platforms: impl IntoIterator<Item = &'a str>) -> Result<Self, String> {
        Self::resolve(std::env::var_os("TAKO_BUILDER").as_deref(), || {
            if !linux_native_ready() {
                return Err(
                    "requires Linux with working user and mount namespaces (unshare)".into(),
                );
            }
            for target in platforms {
                let platform = Platform::parse(target).map_err(|e| e.to_string())?;
                if platform.arch != Platform::host().arch && !binfmt_registered(&platform.arch) {
                    return Err(format!(
                        "requires registered binfmt_misc emulation for {target}"
                    ));
                }
            }
            Ok(())
        })
    }

    fn resolve(
        setting: Option<&OsStr>,
        check_native: impl FnOnce() -> Result<(), String>,
    ) -> Result<Self, String> {
        match setting {
            None => Ok(if check_native().is_ok() {
                Self::AutoNative
            } else {
                Self::Docker
            }),
            Some(value) if value == "docker" => Ok(Self::Docker),
            Some(value) if value == "native" => {
                check_native().map_err(|e| format!("TAKO_BUILDER=native: {e}"))?;
                Ok(Self::Native)
            }
            Some(_) => Err(
                "Set TAKO_BUILDER to 'native' or 'docker', or unset it for automatic selection"
                    .into(),
            ),
        }
    }

    pub fn uses_native(self) -> bool {
        self != Self::Docker
    }

    pub fn can_fallback(self, error: &BuildError) -> bool {
        self == Self::AutoNative && error.is_unsupported()
    }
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

#[cfg(target_os = "linux")]
fn binfmt_registered(arch: &str) -> bool {
    let names: &[&str] = match arch {
        "amd64" => &["qemu-x86_64", "qemu-x86_64-static"],
        "arm64" => &["qemu-aarch64", "qemu-aarch64-static"],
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_auto_selection_can_retry_unsupported_builds() {
        let auto = BuilderChoice::resolve(None, || Ok(())).unwrap();
        let native = BuilderChoice::resolve(Some("native".as_ref()), || Ok(())).unwrap();
        let docker =
            BuilderChoice::resolve(Some("docker".as_ref()), || panic!("probed native")).unwrap();
        assert!(auto.uses_native());
        assert!(native.uses_native());
        assert!(!docker.uses_native());
        let unsupported = BuildError::unsupported("requires BuildKit");
        assert!(auto.can_fallback(&unsupported));
        assert!(!native.can_fallback(&unsupported));
        assert!(!docker.can_fallback(&unsupported));
        assert!(!auto.can_fallback(&BuildError::new("unsupported RUN flag")));
    }

    #[test]
    fn forced_native_reports_failed_capability_check() {
        let unavailable = || Err("requires emulation for linux/arm64".into());
        assert_eq!(
            BuilderChoice::resolve(None, unavailable).unwrap(),
            BuilderChoice::Docker
        );
        let error = BuilderChoice::resolve(Some("native".as_ref()), unavailable).unwrap_err();
        assert!(error.contains("TAKO_BUILDER=native") && error.contains("linux/arm64"));
    }

    #[test]
    fn rejects_aliases_and_typos() {
        for value in [
            "", "auto", "buildx", "true", "false", "1", "0", "on", "off", "Native", "dockre",
        ] {
            let error = BuilderChoice::resolve(Some(value.as_ref()), || panic!("probed native"))
                .unwrap_err();
            assert!(error.contains("native") && error.contains("docker"));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn probes_user_namespaces_differently_for_root_and_rootless() {
        assert!(unshare_probe_args(true).contains(&"--user"));
        assert!(unshare_probe_args(false).contains(&"--map-auto"));
    }
}
