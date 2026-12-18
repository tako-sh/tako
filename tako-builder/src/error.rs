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
