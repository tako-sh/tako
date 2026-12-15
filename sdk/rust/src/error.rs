//! Why the Tako server rejected a request on the internal socket.

use std::{fmt, io};

pub use crate::error_codes::ErrorCode;

impl ErrorCode {
    /// The code a reply's `code` field names, or `None` for a code this SDK
    /// version does not know.
    pub fn from_wire(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|known| known.as_str() == code)
    }

    /// The code of a rejected network call's or KV request's error, when
    /// the server sent one.
    pub fn of(error: &io::Error) -> Option<Self> {
        let inner = error.get_ref()?;
        if let Some(rejected) = inner.downcast_ref::<KvRejected>() {
            return rejected.code;
        }
        inner
            .downcast_ref::<Rejected>()
            .and_then(|rejected| rejected.code)
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A network call the server rejected. The server's diagnostic is not kept:
/// it may describe the recipient's internals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rejected {
    pub code: Option<ErrorCode>,
}

impl fmt::Display for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("network primitive call failed")
    }
}

impl std::error::Error for Rejected {}

/// A KV request the server rejected, with its diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KvRejected {
    pub code: Option<ErrorCode>,
    pub message: String,
}

impl fmt::Display for KvRejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "KV request failed: {}", self.message)
    }
}

impl std::error::Error for KvRejected {}

/// The `code` of an error reply, read leniently.
pub(crate) fn reply_code(response: &serde_json::Value) -> Option<ErrorCode> {
    response
        .get("code")
        .and_then(serde_json::Value::as_str)
        .and_then(ErrorCode::from_wire)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_round_trip_and_unknown_codes_are_unclassified() {
        for code in ErrorCode::ALL {
            assert_eq!(ErrorCode::from_wire(code.as_str()), Some(code));
        }
        assert_eq!(ErrorCode::from_wire("from_a_newer_server"), None);
        let rejected = io::Error::other(Rejected {
            code: Some(ErrorCode::ChannelClosed),
        });
        assert_eq!(ErrorCode::of(&rejected), Some(ErrorCode::ChannelClosed));
        assert_eq!(ErrorCode::of(&io::Error::other("other")), None);
    }
}
