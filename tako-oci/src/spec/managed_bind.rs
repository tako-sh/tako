//! Shared by the OCI controller and the rootless launcher. Both validate
//! the source relative to the same Tako data root before mounting it.
use std::path::Path;

pub(super) fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && !value.starts_with(['-', '.'])
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}

pub(super) fn allowed(relative: &Path, dest: &str, read_only: bool) -> bool {
    let parts: Vec<_> = relative.iter().map(|s| s.to_str().unwrap_or("")).collect();
    match parts.as_slice() {
        ["apps", app, env, "data", "app"] => identifier(app) && identifier(env),
        ["shared", "data", "app"] => dest == "/tako/shared-data",
        ["runtime", "compose", project] => identifier(project) && dest == "/run/tako" && read_only,
        ["runtime", "images", worker] => {
            worker.strip_prefix("worker-").is_some_and(identifier)
                && identifier(worker)
                && dest == "/run/tako-images"
                && read_only
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_workers_only_get_their_private_read_only_directory() {
        let dir = Path::new("runtime/images/worker-a3V2_T");
        let target = "/run/tako-images";
        assert!(allowed(dir, target, true));
        assert!(!allowed(dir, target, false));
        assert!(!allowed(dir, "/run/tako", true));
        for path in [
            "runtime/images",
            "runtime/images/worker-",
            "runtime/images/worker-..",
            "runtime/images/worker-a/worker",
            "runtime/other/worker-a",
            "apps/../prod/data/app",
            "/runtime/images/worker-a",
        ] {
            assert!(!allowed(Path::new(path), target, true), "{path}");
        }
    }
}
