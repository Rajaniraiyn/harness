//! The one error type every backend maps its native codes onto.

use std::borrow::Cow;
use std::error::Error;
use std::fmt;
use std::io;

/// Which deadline expired.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TimeoutPhase {
    /// DNS + TCP/QUIC + TLS handshake ([`crate::transport::CONNECT_TIMEOUT`]).
    Connect,
    /// No progress for [`crate::ClientOptions::idle_timeout`].
    Idle,
}

/// Normalized networking error.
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
    /// No route, refused, reset before a response, or denied by the
    /// data-cost policy.
    Connect(String),
    /// TLS handshake or certificate failure.
    Tls(String),
    /// More redirects than [`crate::transport::MAX_REDIRECTS`].
    TooManyRedirects,
    /// A body exceeded [`crate::Response::bytes_limited`]'s cap, or a
    /// WebSocket message [`crate::ClientOptions::max_ws_message`].
    BodyLimit(u64),
    /// The operation was cancelled (dropped consumer, closed channel).
    Cancelled,
    /// Invalid request: URL, scheme, header, option, close code.
    Invalid(String),
    /// Not available on this target, OS version or library build.
    Unsupported(&'static str),
    /// Malformed response, framing, SSE, line or WebSocket data.
    Protocol(String),
    /// An OS error (`errno` / Win32 code), or a backend failure without one.
    Io(IoError),
    /// A native-stack code that is not an OS code (`CURLcode`,
    /// `NSURLErrorDomain`, WinHTTP-specific codes).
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
    pub fn kind(&self) -> io::ErrorKind {
        self.kind
    }

    /// Raw `errno` / Win32 code when known.
    pub fn raw_os_error(&self) -> Option<i32> {
        self.raw_os_error
    }

    /// Context message supplied by the backend.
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
    pub const fn timeout(phase: TimeoutPhase) -> Self {
        Self::Timeout { phase }
    }

    /// Failure without an OS code ([`io::ErrorKind::Other`]).
    pub fn io(message: impl Into<Cow<'static, str>>) -> Self {
        Self::Io(IoError {
            kind: io::ErrorKind::Other,
            raw_os_error: None,
            message: message.into(),
        })
    }

    /// OS failure with a raw `errno` (Unix) / Win32 code (Windows). Only
    /// codes the current OS defines; native-stack codes use [`Self::backend`].
    pub fn os(code: i32, context: impl Into<Cow<'static, str>>) -> Self {
        Self::Io(IoError {
            kind: io::Error::from_raw_os_error(code).kind(),
            raw_os_error: Some(code),
            message: context.into(),
        })
    }

    /// Native-stack error that is not an OS code.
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
                TimeoutPhase::Connect => "connect timeout",
                TimeoutPhase::Idle => "idle timeout",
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

impl From<rt::sync::oneshot::Cancelled> for NetError {
    fn from(_: rt::sync::oneshot::Cancelled) -> Self {
        Self::Cancelled
    }
}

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
        assert!(matches!(&e, NetError::Io(io) if io.kind() == io::ErrorKind::ConnectionReset));
        let back: io::Error = NetError::os(2, "open").into();
        assert_eq!(back.raw_os_error(), Some(2));
        assert!(matches!(
            NetError::from(io::Error::from(io::ErrorKind::TimedOut)),
            NetError::Timeout {
                phase: TimeoutPhase::Idle
            }
        ));
        assert_eq!(
            NetError::os(2, "open").to_string(),
            "io error: open (os error 2)"
        );
    }

    #[test]
    fn an_unanswered_oneshot_is_a_cancellation() {
        let (tx, rx) = rt::sync::oneshot::channel::<()>();
        drop(tx);
        let err = rt::run(rx).map_err(NetError::from);
        assert_eq!(err, Err(NetError::Cancelled));
    }

    #[test]
    fn backend_codes_are_not_os_codes() {
        let back: io::Error = NetError::backend("curl", 7, "couldn't connect").into();
        assert_eq!(back.raw_os_error(), None);
        assert_eq!(
            NetError::backend("curl", 7, "couldn't connect").to_string(),
            "couldn't connect (curl 7)"
        );
    }
}
