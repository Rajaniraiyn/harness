use std::borrow::Cow;
use std::error::Error;
use std::fmt;
use std::io;

/// Which deadline expired.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TimeoutPhase {
    /// DNS + TCP/QUIC + TLS handshake ([`crate::Timeouts::connect`]).
    Connect,
    /// No bytes received for [`crate::Timeouts::idle`].
    Idle,
    /// Whole exchange, headers through body end ([`crate::Timeouts::total`]).
    Total,
}

/// Normalized networking error; every backend maps its native codes onto it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum NetError {
    /// A deadline expired.
    Timeout {
        /// Which deadline.
        phase: TimeoutPhase,
    },
    /// Host name resolution failed.
    Dns(String),
    /// No route / connection refused / reset before a response.
    Connect(String),
    /// TLS handshake or certificate failure.
    Tls(String),
    /// More redirects than [`crate::Redirects::max`].
    TooManyRedirects,
    /// A body exceeded its [`crate::Response::bytes_limited`] cap, or a
    /// WebSocket message [`crate::ClientOptions::max_ws_message`].
    BodyLimit(u64),
    /// The caller dropped / cancelled the operation.
    Cancelled,
    /// Invalid request (bad URL, method, header, option …).
    Invalid(String),
    /// Not available on this target / OS version.
    Unsupported(&'static str),
    /// Malformed response, WebSocket or SSE framing.
    Protocol(String),
    /// OS error carrying an `errno` / Win32 code.
    Io(IoError),
    /// Native-stack error code that is not an OS code (curl `CURLcode`,
    /// `NSURLErrorDomain`, `HttpEngine` `NetworkException` …).
    Backend {
        /// Error domain, e.g. `"curl"` or `"NSURLErrorDomain"`.
        domain: &'static str,
        /// Native code within `domain`.
        code: i64,
        /// Native description.
        message: String,
    },
}

/// Cloneable snapshot of an [`io::Error`]: kind, raw OS code, message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoError {
    kind: io::ErrorKind,
    raw_os_error: Option<i32>,
    message: Cow<'static, str>,
}

impl IoError {
    /// Kind derived from the OS code (or `Other`).
    #[inline]
    pub fn kind(&self) -> io::ErrorKind {
        self.kind
    }

    /// Raw `errno` / Win32 error when known.
    #[inline]
    pub fn raw_os_error(&self) -> Option<i32> {
        self.raw_os_error
    }

    /// Context message supplied by the backend.
    #[inline]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for IoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)?;
        if let Some(code) = self.raw_os_error {
            write!(f, " (os error {code})")?;
        }
        Ok(())
    }
}

impl NetError {
    /// Timeout in `phase`.
    #[inline]
    pub const fn timeout(phase: TimeoutPhase) -> Self {
        Self::Timeout { phase }
    }

    /// Backend failure without an OS code ([`io::ErrorKind::Other`]).
    #[inline]
    pub fn io(message: impl Into<Cow<'static, str>>) -> Self {
        Self::Io(IoError {
            kind: io::ErrorKind::Other,
            raw_os_error: None,
            message: message.into(),
        })
    }

    /// OS failure with a raw `errno` (Unix) / Win32 code (Windows) — only
    /// codes the current OS defines; native-stack codes use [`Self::backend`].
    #[inline]
    pub fn os(code: i32, context: impl Into<Cow<'static, str>>) -> Self {
        Self::Io(IoError {
            kind: io::Error::from_raw_os_error(code).kind(),
            raw_os_error: Some(code),
            message: context.into(),
        })
    }

    /// Native-stack error that is not an OS code.
    #[inline]
    pub fn backend(domain: &'static str, code: i64, message: impl Into<String>) -> Self {
        Self::Backend {
            domain,
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout { phase } => f.write_str(match phase {
                TimeoutPhase::Connect => "Connect timeout",
                TimeoutPhase::Idle => "Idle timeout",
                TimeoutPhase::Total => "Total timeout",
            }),
            Self::Dns(msg) => write!(f, "dns error: {msg}"),
            Self::Connect(msg) => write!(f, "connect error: {msg}"),
            Self::Tls(msg) => write!(f, "tls error: {msg}"),
            Self::TooManyRedirects => f.write_str("too many redirects"),
            Self::BodyLimit(max) => write!(f, "response body exceeded {max} bytes"),
            Self::Cancelled => f.write_str("request cancelled"),
            Self::Invalid(msg) => write!(f, "invalid request: {msg}"),
            Self::Unsupported(what) => write!(f, "unsupported: {what}"),
            Self::Protocol(msg) => write!(f, "protocol error: {msg}"),
            Self::Io(err) => write!(f, "io error: {err}"),
            Self::Backend {
                domain,
                code,
                message,
            } => write!(f, "{message} ({domain} {code})"),
        }
    }
}

impl Error for NetError {}

impl From<io::Error> for NetError {
    fn from(err: io::Error) -> Self {
        if err.kind() == io::ErrorKind::TimedOut {
            return Self::timeout(TimeoutPhase::Idle);
        }
        Self::Io(IoError {
            kind: err.kind(),
            raw_os_error: err.raw_os_error(),
            message: err.to_string().into(),
        })
    }
}

impl From<NetError> for io::Error {
    fn from(err: NetError) -> Self {
        let kind = match &err {
            NetError::Timeout { .. } => io::ErrorKind::TimedOut,
            NetError::Cancelled => io::ErrorKind::Interrupted,
            NetError::Invalid(_) => io::ErrorKind::InvalidInput,
            NetError::Unsupported(_) => io::ErrorKind::Unsupported,
            NetError::Protocol(_) | NetError::BodyLimit(_) => io::ErrorKind::InvalidData,
            NetError::Connect(_) => io::ErrorKind::ConnectionRefused,
            NetError::Io(e) => match e.raw_os_error {
                Some(code) => return Self::from_raw_os_error(code),
                None => e.kind,
            },
            _ => io::ErrorKind::Other,
        };
        Self::new(kind, err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_roundtrip_keeps_kind_and_code() {
        let e: NetError = io::Error::from(io::ErrorKind::ConnectionReset).into();
        match &e {
            NetError::Io(io) => assert_eq!(io.kind(), io::ErrorKind::ConnectionReset),
            other => panic!("{other:?}"),
        }
        let back: io::Error = NetError::os(2, "open").into();
        assert_eq!(back.raw_os_error(), Some(2));
        assert!(matches!(
            NetError::from(io::Error::from(io::ErrorKind::TimedOut)),
            NetError::Timeout { .. }
        ));
    }

    #[test]
    fn backend_codes_are_not_os_codes() {
        let e = NetError::backend("curl", 7, "couldn't connect");
        let back: io::Error = e.into();
        assert_eq!(back.raw_os_error(), None);
    }
}
