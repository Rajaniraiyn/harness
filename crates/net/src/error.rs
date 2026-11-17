use std::error::Error;
use std::fmt;
use std::num::NonZeroU16;

const HTTP_500: NonZeroU16 = match NonZeroU16::new(500) {
    Some(n) => n,
    None => panic!("500 is non-zero"),
};

/// Normalized networking error across OS backends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetError {
    /// The operation timed out.
    Timeout,
    /// DNS resolution failed.
    Dns(String),
    /// TLS / certificate failure.
    Tls(String),
    /// Caller or OS cancelled the transfer.
    Cancelled,
    /// Offline / no route to host.
    Offline(String),
    /// HTTP status considered an error by policy (optional use by callers).
    Status(NonZeroU16),
    /// Invalid request (bad URL, method, etc.).
    Invalid(String),
    /// Platform backend is not implemented on this target.
    Unsupported(&'static str),
    /// Underlying I/O or OS error.
    Io(String),
    /// Protocol / framing error (WebSocket, SSE, etc.).
    Protocol(String),
}

impl NetError {
    /// Build [`NetError::Status`] from a raw code (`0` maps to `500`).
    #[inline]
    pub const fn status(code: u16) -> Self {
        match NonZeroU16::new(code) {
            Some(c) => Self::Status(c),
            None => Self::Status(HTTP_500),
        }
    }
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("request timed out"),
            Self::Dns(msg) => write!(f, "dns error: {msg}"),
            Self::Tls(msg) => write!(f, "tls error: {msg}"),
            Self::Cancelled => f.write_str("request cancelled"),
            Self::Offline(msg) => write!(f, "offline: {msg}"),
            Self::Status(code) => write!(f, "http status {code}"),
            Self::Invalid(msg) => write!(f, "invalid request: {msg}"),
            Self::Unsupported(backend) => write!(f, "unsupported backend: {backend}"),
            Self::Io(msg) => write!(f, "io error: {msg}"),
            Self::Protocol(msg) => write!(f, "protocol error: {msg}"),
        }
    }
}

impl Error for NetError {}

impl From<std::io::Error> for NetError {
    #[inline]
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}
