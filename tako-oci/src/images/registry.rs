//! Resolve mutable names once, then copy an immutable manifest with skopeo.
//! Never echo source URLs, credentials or registry responses into logs.
use super::parse_id;
use std::{
    fs,
    io::{self, Read},
    path::Path,
    process::Stdio,
    time::Duration,
};
use tokio::{process::Command, time::timeout};

fn reference(source: &str) -> Result<(&str, Option<&str>), String> {
    let name = source.strip_prefix("docker://").unwrap_or(source);
    if name.is_empty()
        || name.len() > 1024
        || name.starts_with(['-', '.', '/'])
        || name.contains("://")
        || !name
            .bytes()
            .all(|v| v.is_ascii_alphanumeric() || b"./_:@-[]".contains(&v))
    {
        return Err("invalid image registry reference".into());
    }
    let Some((path, digest)) = name.split_once('@') else {
        return Ok((name, None));
    };
    if path.is_empty() || !digest.starts_with("sha256:") || parse_id(digest).is_err() {
        return Err("invalid registry manifest digest".into());
    }
    Ok((path, Some(digest)))
}

fn pinned(name: &str, pin: &str) -> String {
    // A port in a registry authority is not an image tag.
    let repo = match name.rsplit_once(':') {
        Some((repo, tag)) if !tag.contains('/') => repo,
        _ => name,
    };
    format!("docker://{repo}@{pin}")
}

const SKOPEO: &str = "/usr/bin/skopeo";

fn require_skopeo(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    if !path
        .metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    {
        return Err("Registry pulls require /usr/bin/skopeo. Install skopeo on the server or deploy an uploaded image.".into());
    }
    Ok(())
}

fn unit_name() -> String {
    let mut bytes = [0u8; 8];
    let random = fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok();
    if !random {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos() as u64);
        bytes = (std::process::id() as u64 ^ nanos).to_le_bytes();
    }
    format!("tako-skopeo-{}.service", hex::encode(bytes))
}

struct SkopeoUnit {
    name: String,
    done: bool,
}

impl SkopeoUnit {
    fn new() -> Self {
        Self {
            name: unit_name(),
            done: false,
        }
    }

    fn disarm(&mut self) {
        self.done = true;
    }

    async fn cleanup(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        let commands: [&[&str]; 2] = [
            &[
                "--user",
                "kill",
                "--kill-whom=all",
                "--signal=KILL",
                self.name.as_str(),
            ],
            &["--user", "stop", self.name.as_str()],
        ];
        for args in commands {
            let _ = timeout(
                Duration::from_secs(5),
                Command::new("systemctl")
                    .args(args.iter().copied())
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status(),
            )
            .await;
        }
    }
}

impl Drop for SkopeoUnit {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        let name = self.name.clone();
        let spawned = std::thread::Builder::new()
            .name("tako-skopeo-cleanup".into())
            .spawn(move || {
                let commands: [&[&str]; 2] = [
                    &["--user", "kill", "--kill-whom=all", "--signal=KILL"],
                    &["--user", "stop"],
                ];
                for args in commands {
                    let _ = std::process::Command::new("systemctl")
                        .args(args.iter().copied())
                        .arg(&name)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "Could not schedule skopeo unit cleanup");
        }
    }
}

fn skopeo(arch: &str, stage: &Path, seconds: u64, unit: &str) -> Command {
    // The supervisor is UID 0 inside the mapped namespace. Registry tools
    // must see the real service account for its policy, credentials and
    // cache paths. Only the verified local layout enters the unpacker.
    let mut cmd = Command::new("/usr/bin/systemd-run");
    cmd.kill_on_drop(true)
        .current_dir(stage)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .args([
            "--user",
            "--wait",
            "--pipe",
            "--quiet",
            "--collect",
            "--service-type=exec",
            "--same-dir",
            "--expand-environment=no",
        ])
        .arg(format!("--unit={unit}"))
        .args([
            "--property=NoNewPrivileges=yes",
            "--property=UMask=0077",
            "--property=LimitFSIZE=536870912",
        ])
        .arg(format!("--property=RuntimeMaxSec={seconds}"))
        .arg(format!("--setenv=TMPDIR={}", stage.display()));
    // A transient unit inherits the user manager's environment, which can
    // differ from the runtime unit's. Pass only configured registry network
    // settings by name. Proxy credentials must never appear in argv.
    for name in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "no_proxy",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
    ] {
        if std::env::var_os(name).is_some() {
            cmd.arg(format!("--setenv={name}"));
        }
    }
    cmd.args([
        "--",
        SKOPEO,
        "--override-os",
        "linux",
        "--override-arch",
        arch,
    ]);
    cmd
}

// The dir: transport preserves original config bytes, including Docker
// health checks. Repack only the local object names, never blob contents.
fn arrange(layout: &Path, digest: &str) -> io::Result<()> {
    let objects = layout.join("blobs/sha256");
    fs::create_dir_all(&objects)?;
    for file in fs::read_dir(layout)? {
        let file = file?;
        let name = file.file_name();
        if let Some(hex) = name
            .to_str()
            .filter(|s| s.len() == 64 && parse_id(s).is_ok())
        {
            super::check(file.file_type()?.is_file(), "invalid registry object")?;
            fs::rename(file.path(), objects.join(hex))?;
        }
    }
    let manifest = super::read(&layout.join("manifest.json"), super::admission::METADATA)?;
    let hex = parse_id(digest)?;
    super::check(
        super::sha(&manifest) == hex,
        "registry manifest digest mismatch",
    )?;
    fs::rename(layout.join("manifest.json"), objects.join(hex))
}

// Skopeo creates the directory and renames temporary blobs while the
// periodic scan is in progress. A directory entry can therefore disappear
// between readdir and stat. Only the live scan can tolerate that race.
// Once the writer exits, require a complete scan before admitting any blob.
#[derive(Clone, Copy)]
enum Scan {
    Downloading,
    Complete,
}

impl Scan {
    fn inspect<T>(self, result: io::Result<T>) -> io::Result<Option<T>> {
        match result {
            Err(e) if matches!(self, Self::Downloading) && e.kind() == io::ErrorKind::NotFound => {
                Ok(None)
            }
            other => other.map(Some),
        }
    }
}

fn check_budget(layout: &Path, scan: Scan) -> io::Result<()> {
    let Some(files) = scan.inspect(fs::read_dir(layout))? else {
        return Ok(());
    };
    let mut budget = (512u64 << 20) + 2 * super::admission::METADATA;
    for (index, file) in files.enumerate() {
        let Some(meta) = scan.inspect(file?.metadata())? else {
            continue;
        };
        super::check(
            index < 1056 && meta.is_file() && meta.len() <= budget,
            "registry image exceeds storage budget",
        )?;
        budget -= meta.len();
    }
    Ok(())
}

// External errors can contain registry credentials, signed blob URLs and
// attacker-controlled response text. Only expose known failure categories.
fn copy_failure(stderr: &[u8]) -> &'static str {
    let detail = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    for (pattern, reason) in [
        ("policy.json", "image trust policy unavailable"),
        ("rejected by policy", "image rejected by trust policy"),
        ("toomanyrequests", "registry rate limit"),
        ("429 too many requests", "registry rate limit"),
        ("unauthorized", "registry authentication required"),
        (
            "authentication required",
            "registry authentication required",
        ),
        ("manifest unknown", "manifest missing"),
        ("no such host", "registry name resolution failed"),
        ("certificate", "registry certificate validation failed"),
        ("permission denied", "permission denied"),
        ("no space left", "insufficient storage"),
        ("no such file", "file unavailable"),
        ("timeout", "network timeout"),
        ("connection", "network connection failed"),
        (
            "initializing destination",
            "destination initialization failed",
        ),
        ("initializing source", "source initialization failed"),
        ("writing blob", "blob write failed"),
        ("reading blob", "blob read failed"),
        ("digest", "digest verification failed"),
    ] {
        if detail.contains(pattern) {
            return reason;
        }
    }
    "registry copy error"
}

async fn abort_copy(unit: &mut SkopeoUnit, child: &mut tokio::process::Child) {
    unit.cleanup().await;
    if timeout(Duration::from_secs(5), child.wait()).await.is_err() {
        let _ = child.kill().await;
        let _ = timeout(Duration::from_secs(1), child.wait()).await;
    }
}

pub(super) async fn copy(
    source: &str,
    platform: Option<&str>,
    layout: &Path,
) -> Result<String, String> {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        _ => return Err("unsupported server image architecture".into()),
    };
    if let Some(p) = platform
        && p != format!("linux/{arch}")
        && !(arch == "arm64" && p == "linux/arm64/v8")
    {
        return Err(format!("image platform must be linux/{arch}"));
    }
    let stage = layout.parent().ok_or("invalid image staging directory")?;
    let (name, requested) = reference(source)?;
    require_skopeo(Path::new(SKOPEO))?;
    let pin = match requested {
        Some(pin) => pin.to_owned(),
        None => {
            let mut unit = SkopeoUnit::new();
            let output = timeout(
                Duration::from_secs(90),
                skopeo(arch, stage, 90, &unit.name)
                    .args([
                        "inspect",
                        "--no-tags",
                        "--format",
                        "{{.Digest}}",
                        "--",
                        &format!("docker://{name}"),
                    ])
                    .output(),
            )
            .await;
            match output {
                Ok(Ok(output)) if output.status.success() => {
                    unit.disarm();
                    String::from_utf8(output.stdout)
                        .map_err(|_| "invalid registry response")?
                        .trim()
                        .to_owned()
                }
                Ok(Ok(_)) => {
                    unit.cleanup().await;
                    return Err("could not resolve registry image digest".into());
                }
                Ok(Err(e)) => {
                    unit.cleanup().await;
                    return Err(format!("could not start skopeo: {e}"));
                }
                Err(_) => {
                    unit.cleanup().await;
                    return Err("registry lookup timed out".into());
                }
            }
        }
    };
    if !pin.starts_with("sha256:") || parse_id(&pin).is_err() {
        return Err("unsupported registry digest".into());
    }
    // Work with fixed local names, independent of colons in user paths.
    let file = layout
        .file_name()
        .and_then(|p| p.to_str())
        .ok_or("invalid layout name")?;
    let mut unit = SkopeoUnit::new();
    let mut child = match skopeo(arch, stage, 1200, &unit.name)
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .args([
            "copy",
            "--preserve-digests",
            "--digestfile",
            "digest",
            "--",
            &pinned(name, &pin),
            &format!("dir:{file}"),
        ])
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            unit.cleanup().await;
            return Err(format!("could not start skopeo: {error}"));
        }
    };
    let mut stderr = child.stderr.take().expect("piped copy stderr");
    let mut diagnostic = Vec::new();
    let capture = async {
        use tokio::io::AsyncReadExt;
        (&mut stderr)
            .take(16 * 1024)
            .read_to_end(&mut diagnostic)
            .await?;
        tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await?;
        Ok::<_, io::Error>(())
    };
    let wait = async {
        loop {
            tokio::select! {
                status=child.wait()=>break status,
                _=tokio::time::sleep(Duration::from_millis(500))=>check_budget(layout, Scan::Downloading)?,
            }
        }
    };
    let joined = timeout(Duration::from_secs(1200), async {
        tokio::try_join!(wait, capture)
    })
    .await;
    let (status, ()) = match joined {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => {
            abort_copy(&mut unit, &mut child).await;
            return Err(error.to_string());
        }
        Err(_) => {
            abort_copy(&mut unit, &mut child).await;
            return Err("registry download timed out".into());
        }
    };
    if !status.success() {
        unit.cleanup().await;
        return Err(format!(
            "failed to copy the pinned registry image ({status}, {})",
            copy_failure(&diagnostic)
        ));
    }
    unit.disarm();
    let digest = super::read(&stage.join("digest"), 256).map_err(|e| e.to_string())?;
    let value = std::str::from_utf8(&digest)
        .map_err(|_| "invalid destination digest")?
        .trim();
    if !value.starts_with("sha256:") || parse_id(value).is_err() {
        return Err("invalid copied manifest digest".into());
    }
    check_budget(layout, Scan::Complete)
        .and_then(|()| arrange(layout, value))
        .map_err(|e| e.to_string())?;
    Ok(value.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_live_budget_scans_tolerate_a_renamed_blob() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let layout = root.path().join("registry");
        check_budget(&layout, Scan::Downloading)?;
        assert!(check_budget(&layout, Scan::Complete).is_err());
        fs::create_dir(&layout)?;
        let temp = layout.join("temporary");
        fs::write(&temp, "layer")?;
        let entry = fs::read_dir(&layout)?.next().unwrap()?;
        fs::rename(temp, layout.join("digest"))?;
        assert!(Scan::Downloading.inspect(entry.metadata())?.is_none());
        assert!(Scan::Complete.inspect(entry.metadata()).is_err());
        check_budget(&layout, Scan::Complete)?;
        fs::create_dir(layout.join("invalid"))?;
        for scan in [Scan::Downloading, Scan::Complete] {
            assert!(check_budget(&layout, scan).is_err());
        }
        Ok(())
    }

    #[test]
    fn registry_pull_checks_its_executable_before_spawning() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("skopeo");
        assert!(
            require_skopeo(&path)
                .unwrap_err()
                .contains("/usr/bin/skopeo")
        );
        fs::write(&path, b"").unwrap();
        assert!(require_skopeo(&path).is_err());
        assert!(require_skopeo(Path::new("/bin/sh")).is_ok());
    }

    #[test]
    fn registry_diagnostics_omit_remote_text_and_credentials() {
        assert_eq!(
            copy_failure(b"reading blob https://host/private?token=secret: unauthorized"),
            "registry authentication required"
        );
        assert_eq!(
            copy_failure(b"private.example/secrets"),
            "registry copy error"
        );
        assert_eq!(
            copy_failure(b"open /etc/containers/policy.json: no such file"),
            "image trust policy unavailable"
        );
    }

    #[test]
    fn docker_dir_transport_preserves_config_identity_and_healthcheck() -> io::Result<()> {
        use super::super::{Mapping, admission, sha};
        use serde_json::json;
        use std::io::Write;

        let stage = tempfile::tempdir()?;
        let layout = stage.path().join("registry");
        fs::create_dir(&layout)?;
        let raw = [0u8; 1024];
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), Default::default());
        gzip.write_all(&raw)?;
        let layer = gzip.finish()?;
        let config = serde_json::to_vec(&json!({
            "architecture":if cfg!(target_arch="aarch64") {"arm64"} else {"amd64"},
            "os":"linux",
            "rootfs":{"type":"layers","diff_ids":[format!("sha256:{}",sha(&raw))]},
            "config":{"Healthcheck":{"Test":["CMD","true"]}}
        }))?;
        fs::write(layout.join(sha(&config)), &config)?;
        fs::write(layout.join(sha(&layer)), &layer)?;
        let manifest = serde_json::to_vec(&json!({
            "schemaVersion":2,
            "mediaType":"application/vnd.docker.distribution.manifest.v2+json",
            "config":{
                "mediaType":"application/vnd.docker.container.image.v1+json",
                "digest":format!("sha256:{}",sha(&config)), "size":config.len()
            },
            "layers":[{
                "mediaType":"application/vnd.docker.image.rootfs.diff.tar.gzip",
                "digest":format!("sha256:{}",sha(&layer)), "size":layer.len()
            }]
        }))?;
        fs::write(layout.join("manifest.json"), &manifest)?;
        let digest = format!("sha256:{}", sha(&manifest));
        check_budget(&layout, Scan::Complete)?;
        assert!(arrange(&layout, &format!("sha256:{}", sha(&layer))).is_err());
        arrange(&layout, &digest)?;
        let admitted = admission::stage(
            &layout,
            &stage.path().join("prepared"),
            &digest,
            &Mapping {
                uid: "0 1000 1".into(),
                gid: "0 1000 1".into(),
            },
        )?;
        assert_eq!(config, admitted);
        Ok(())
    }

    #[test]
    fn skopeo_units_are_unique_and_named_per_command() {
        let first = unit_name();
        let second = unit_name();
        assert_ne!(first, second);
        assert!(first.starts_with("tako-skopeo-") && first.ends_with(".service"));
        let stage = tempfile::tempdir().unwrap();
        let cmd = skopeo("amd64", stage.path(), 30, &first);
        let expected = format!("--unit={first}");
        assert!(
            cmd.as_std()
                .get_args()
                .any(|arg| arg.to_string_lossy() == expected)
        );
        for name in ["HTTPS_PROXY", "https_proxy", "SSL_CERT_FILE", "NO_PROXY"] {
            let option = format!("--setenv={name}");
            let passed = cmd
                .as_std()
                .get_args()
                .find(|arg| arg.to_string_lossy().starts_with(&option));
            assert_eq!(
                passed,
                std::env::var_os(name).map(|_| std::ffi::OsStr::new(&option))
            );
        }
    }

    #[test]
    fn pin_preserves_registry_authority_and_forbids_other_transports() {
        assert_eq!(
            pinned("registry:5000/app:tag", "sha256:d"),
            "docker://registry:5000/app@sha256:d"
        );
        assert_eq!(
            pinned("registry:5000/app", "sha256:d"),
            "docker://registry:5000/app@sha256:d"
        );
        for name in [
            "file:///etc",
            "docker://--authfile",
            "r@sha256:zzz",
            "user:pass@registry/repo",
            "docker://a\n",
        ] {
            assert!(reference(name).is_err(), "{name}");
        }
    }
}
