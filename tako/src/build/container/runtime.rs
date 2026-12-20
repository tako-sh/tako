//! Final stage shared by Go and Rust applications.
use super::{Dockerfile, SLIM};

// Inspect ELF metadata in the builder without running the user's binaries.
// A Go or Rust app can include several executables (hooks and workers).
const CHECK_OPENSSL: &str = r#"set -eu
command -v readelf >/dev/null
mkdir -p /tako-libs
if find /out -type f -perm /111 -exec readelf -d {} + 2>/dev/null | grep -Eq '\(NEEDED\).*\[lib(ssl|crypto)\.so\.3\]'; then
    touch /tako-libs/openssl
fi"#;

pub(super) fn finish(file: &mut Dockerfile) {
    file.run(&["sh", "-ec", CHECK_OPENSSL]);
    file.line(&format!("FROM {SLIM} AS runtime"));
    file.line("RUN --mount=from=build,source=/tako-libs,target=/tako-libs if [ -f /tako-libs/openssl ]; then apt-get update && apt-get install -y --no-install-recommends libssl3 && rm -rf /var/lib/apt/lists/*; fi");
    // Installing Debian's ca-certificates package in the final stage would
    // also pull in the openssl CLI. Every builder already has the trust bundle.
    file.line(
        "COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt",
    );
    file.line("ENV SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiled_runtime_has_tls_roots_and_only_conditional_openssl() {
        let mut file = Dockerfile::default();
        finish(&mut file);
        let (builder, release) = file
            .body
            .split_once("FROM debian:bookworm-slim@sha256:")
            .unwrap();
        assert!(builder.contains("readelf"));
        assert!(release.contains("COPY --from=build /etc/ssl/certs/ca-certificates.crt"));
        assert!(release.contains("if [ -f /tako-libs/openssl ]; then apt-get"));
    }
}
