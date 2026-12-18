use std::fmt;

#[derive(Debug)]
pub struct BuildError(pub String);

impl BuildError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BuildError {}

impl From<std::io::Error> for BuildError {
    fn from(value: std::io::Error) -> Self {
        Self(value.to_string())
    }
}

impl From<String> for BuildError {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for BuildError {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

pub type Result<T> = std::result::Result<T, BuildError>;

/// Whether a build failed because the Dockerfile uses a feature this builder
/// does not implement, rather than because the build itself failed.
pub fn is_unsupported_feature_error(message: &str) -> bool {
    if [
        "RUN exited with status",
        "RUN timed out",
        "RUN was killed by signal",
        "RUN wait failed",
        "RUN execute command failed",
        "RUN user namespace setup failed",
        "RUN switch RUN user",
    ]
    .iter()
    .any(|marker| message.contains(marker))
    {
        return false;
    }
    [
        "unsupported Dockerfile instruction",
        "unsupported COPY",
        "unsupported RUN",
        "unsupported FROM",
        "unsupported HEALTHCHECK",
        "unsupported variable expansion",
        "is not supported",
        "are not supported",
        "is not allowed",
        "heredocs are only supported",
        "cannot contain heredocs",
    ]
    .iter()
    .any(|marker| message.contains(marker))
}

#[cfg(test)]
mod tests {
    use super::is_unsupported_feature_error;

    #[test]
    fn classifies_unsupported_syntax_without_matching_run_failures() {
        assert!(is_unsupported_feature_error(
            "Dockerfile line 3: COPY: COPY flag --link is not supported"
        ));
        assert!(is_unsupported_feature_error(
            "Dockerfile line 2: RUN: unsupported RUN flag '--security'"
        ));
        assert!(is_unsupported_feature_error(
            "remote ADD sources are not supported"
        ));
        assert!(!is_unsupported_feature_error(
            "Dockerfile line 4: RUN: RUN exited with status 1\n--- RUN output ---\nfeature not supported"
        ));
        assert!(!is_unsupported_feature_error(
            "Dockerfile line 4: RUN: RUN timed out after 10s"
        ));
    }
}
