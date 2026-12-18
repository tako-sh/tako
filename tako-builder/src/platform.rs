use std::fmt;
use std::str::FromStr;

use crate::{BuildError, Result};

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Platform {
    pub os: String,
    pub arch: String,
    pub variant: Option<String>,
}

impl Platform {
    pub fn parse(raw: &str) -> Result<Self> {
        let mut parts = raw.split('/');
        let os = parts.next().unwrap_or_default();
        let arch = parts.next().unwrap_or_default();
        let variant = parts.next().map(str::to_string);
        if os != "linux" || parts.next().is_some() {
            return Err(BuildError::new(format!(
                "unsupported platform '{raw}'; expected linux/amd64 or linux/arm64"
            )));
        }
        let arch = match arch {
            "amd64" | "x86_64" => "amd64",
            "arm64" | "aarch64" => "arm64",
            _ => {
                return Err(BuildError::new(format!(
                    "unsupported platform '{raw}'; expected linux/amd64 or linux/arm64"
                )));
            }
        };
        if let Some(v) = &variant {
            let ok = (arch == "arm64" && v == "v8") || (arch == "amd64" && v == "v1");
            if !ok {
                return Err(BuildError::new(format!("unsupported platform '{raw}'")));
            }
        }
        Ok(Self {
            os: "linux".into(),
            arch: arch.into(),
            variant,
        })
    }

    pub fn linux_arch(&self) -> &str {
        &self.arch
    }

    pub fn host() -> Self {
        let arch = match std::env::consts::ARCH {
            "aarch64" => "arm64",
            "x86_64" => "amd64",
            other => other,
        };
        Self {
            os: "linux".into(),
            arch: arch.into(),
            variant: None,
        }
    }

    pub fn matches_manifest(&self, os: &str, arch: &str, variant: Option<&str>) -> bool {
        if os != self.os || arch != self.arch {
            return false;
        }
        match (self.arch.as_str(), variant) {
            ("arm64", None | Some("v8")) => true,
            ("amd64", None | Some("v1")) => true,
            _ => false,
        }
    }
}

impl Default for Platform {
    fn default() -> Self {
        Self::host()
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.os, self.arch)
    }
}

impl FromStr for Platform {
    type Err = BuildError;
    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}
