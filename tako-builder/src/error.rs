use std::fmt;

/// Only an explicitly unsupported build feature can trigger a Docker retry.
/// The helper process serializes this error along with the build result.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub enum BuildError {
    Failed(String),
    Unsupported(String),
}

impl BuildError {
    pub fn new(message: impl Into<String>) -> Self {
        Self::Failed(message.into())
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::Unsupported(message.into())
    }

    pub fn is_unsupported(&self) -> bool {
        matches!(self, Self::Unsupported(_))
    }

    pub fn context(self, context: impl fmt::Display) -> Self {
        match self {
            Self::Failed(message) => Self::Failed(format!("{context}: {message}")),
            Self::Unsupported(message) => Self::Unsupported(format!("{context}: {message}")),
        }
    }
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed(message) | Self::Unsupported(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for BuildError {}

impl From<std::io::Error> for BuildError {
    fn from(value: std::io::Error) -> Self {
        Self::new(value.to_string())
    }
}

impl From<String> for BuildError {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<&str> for BuildError {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

pub type Result<T> = std::result::Result<T, BuildError>;
