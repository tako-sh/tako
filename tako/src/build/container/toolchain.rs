//! The toolchain is selected before either base image. Official multi-platform
//! images supply the target Linux binaries, even when building on another OS.
use super::{BuildAdapter, Dockerfile};

struct Distribution {
    name: &'static str,
    stable: &'static str,
    variant: &'static str,
    digest: &'static str,
}

impl BuildAdapter {
    fn distribution(self) -> Option<Distribution> {
        Some(match self {
            Self::Bun => Distribution {
                name: "oven/bun",
                stable: "1.5.0",
                variant: "",
                digest: "01967713f1169462f5d7a800801b3371a1061262bb44b9425a9049cee5d8eed8",
            },
            Self::Node => Distribution {
                name: "node",
                stable: "24.24.0",
                variant: "-bookworm-slim",
                digest: "115c0283a4266dd3efe6c0cd3841738842d8fd66fb8b4fd2eebbaee2ff7d27b8",
            },
            Self::Go => Distribution {
                name: "golang",
                stable: "1.27.4",
                variant: "-bookworm",
                digest: "ce59b41415e2524ae99926fe1f37ce48ba8c194dcbd2a56a65436cdcefa2bd34",
            },
            Self::Rust => Distribution {
                name: "rust",
                stable: "1.100.1",
                variant: "-bookworm",
                digest: "e8e9a26557403bec5a37ba8b0c3f57ec0992f984ade7dee820071ab418a86b85",
            },
            Self::Unknown => return None,
        })
    }

    pub(crate) fn stable_version(self) -> Option<&'static str> {
        Some(self.distribution()?.stable)
    }

    pub(super) fn toolchain(self, pin: Option<&str>) -> Result<Toolchain, String> {
        let dist = self
            .distribution()
            .ok_or("Use a Dockerfile for this runtime")?;
        let version = pin.unwrap_or(dist.stable);
        let mut image = format!("{}:{version}{}", dist.name, dist.variant);
        if version == dist.stable {
            image.push_str("@sha256:");
            image.push_str(dist.digest);
        }
        Ok(Toolchain {
            adapter: self,
            pinned: pin.is_some(),
            version: version.to_owned(),
            image,
        })
    }
}

pub(super) struct Toolchain {
    adapter: BuildAdapter,
    pinned: bool,
    version: String,
    image: String,
}

impl Toolchain {
    /// Bun 1.5 introduced program files. A major-only pin selects the latest
    /// release of that major, just as it does in the provider image tag.
    pub fn bun_program_compiler(&self, base: Option<&str>) -> Option<&'static str> {
        let mut parts = self.version.split('.');
        let major = parts.next()?.parse::<u64>().ok()?;
        let minor = parts.next().and_then(|part| part.parse::<u64>().ok());
        if self.adapter != BuildAdapter::Bun
            || major == 0
            || (major == 1 && minor.is_some_and(|v| v < 5))
        {
            return None;
        }
        Some(if base.is_some_and(|base| base != self.image) {
            "/opt/tako/bun/bin/bun"
        } else {
            "/usr/local/bin/bun"
        })
    }

    pub fn stage(&self, file: &mut Dockerfile, stage: &str, base: Option<&str>) {
        // Reuse a ready-made stage when no override is requested. Avoid
        // shipping a second runtime underneath the selected version.
        let base = base.unwrap_or(&self.image);
        file.line(&format!("FROM {base} AS {stage}"));
        if base != self.image {
            self.install(file);
        } else if self.pinned && self.adapter == BuildAdapter::Rust {
            file.line("ENV RUSTUP_TOOLCHAIN=$RUST_VERSION");
        }
        if self.pinned && self.adapter == BuildAdapter::Go {
            file.line("ENV GOTOOLCHAIN=local");
        }
    }

    // Assemble just the requested executables in the provider image. This
    // keeps absolute symlinks and entrypoint scripts from leaking into a
    // custom base, and works when the destination runs as a non-root user.
    fn install_js(&self, file: &mut Dockerfile, prepare: &str) {
        let id = self.adapter.id();
        let stage = format!("tako-{id}-tools");
        file.tools.entry(id).or_insert_with(|| {
            format!(
                "FROM {} AS {stage}\nRUN mkdir -p /tools/bin && {prepare}\n",
                self.image
            )
        });
        file.line(&format!("COPY --from={stage} /tools/ /opt/tako/{id}/"));
    }

    pub fn install(&self, file: &mut Dockerfile) {
        let source = &self.image;
        match self.adapter {
            BuildAdapter::Bun => {
                self.install_js(file, "cp -p /usr/local/bin/bun /tools/bin/ && ln -s bun /tools/bin/bunx && mkdir /tools/fallback && ln -s ../bin/bun /tools/fallback/node");
                file.line("ENV PATH=/opt/tako/bun/bin:$PATH:/opt/tako/bun/fallback BUN_INSTALL_BIN=/opt/tako/bun/bin");
            }
            BuildAdapter::Node => {
                self.install_js(file, "cp /usr/local/bin/node /tools/bin/ && mkdir -p /tools/lib/node_modules && cp -a /usr/local/lib/node_modules/npm /tools/lib/node_modules/ && ln -s ../lib/node_modules/npm/bin/npm-cli.js /tools/bin/npm && ln -s ../lib/node_modules/npm/bin/npx-cli.js /tools/bin/npx");
                file.line("ENV PATH=/opt/tako/node/bin:$PATH");
            }
            BuildAdapter::Go => {
                file.line(&format!(
                    "COPY --from={source} /usr/local/go/ /opt/tako/go/"
                ));
                file.line("ENV GOROOT=/opt/tako/go GOPATH=/go PATH=/opt/tako/go/bin:/go/bin:$PATH");
            }
            BuildAdapter::Rust => {
                // Official Rust images contain a single complete toolchain.
                // Run its binaries directly so rustup cannot switch versions.
                file.line(&format!(
                    "COPY --from={source} /usr/local/rustup/toolchains/*/ /opt/tako/rust/"
                ));
                file.line("ENV CARGO_HOME=/usr/local/cargo PATH=/opt/tako/rust/bin:/usr/local/cargo/bin:$PATH");
            }
            BuildAdapter::Unknown => unreachable!(),
        }
    }
}
