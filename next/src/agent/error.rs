//! The agent error type.

use std::fmt;

/// What went wrong in an agent operation. Never carries secrets.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The HTTP stack failed.
    Net(net::Error),
    /// A local I/O operation failed.
    Io(std::io::ErrorKind),
    /// The provider answered with an error status.
    Api {
        /// The HTTP status.
        status: net::Status,
        /// The provider's error class.
        kind: ApiKind,
        /// The provider's message.
        message: Box<str>,
    },
    /// A response or input could not be decoded.
    Decode(&'static str),
    /// A size or step limit was exceeded.
    Limit(&'static str),
    /// The credential lookup failed.
    Credentials(&'static str),
}

/// The class of a provider API error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ApiKind {
    /// The credentials were rejected.
    Auth,
    /// Too many requests.
    RateLimited,
    /// The provider is overloaded.
    Overloaded,
    /// The request was malformed.
    InvalidRequest,
    /// The provider failed.
    Server,
    /// Anything else.
    Other,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Net(e) => write!(f, "network error: {e}"),
            Self::Io(kind) => write!(f, "i/o error: {kind}"),
            Self::Api {
                status,
                kind,
                message,
            } => {
                write!(f, "api error {} ({kind:?}): {message}", status.get())
            }
            Self::Decode(what) => write!(f, "decode error: {what}"),
            Self::Limit(what) => write!(f, "limit exceeded: {what}"),
            Self::Credentials(what) => write!(f, "credentials: {what}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Net(e) => Some(e),
            _ => None,
        }
    }
}

impl From<net::Error> for Error {
    fn from(e: net::Error) -> Self {
        Self::Net(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.kind())
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use super::*;

    #[test]
    fn io_keeps_kind() {
        let e = Error::from(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert!(matches!(e, Error::Io(std::io::ErrorKind::NotFound)));
        assert!(e.source().is_none());
    }

    #[test]
    fn display_is_plain() {
        assert_eq!(Error::Decode("bad").to_string(), "decode error: bad");
        assert_eq!(
            Error::Credentials("variable not set").to_string(),
            "credentials: variable not set"
        );
        assert_eq!(Error::Limit("steps").to_string(), "limit exceeded: steps");
    }
}
