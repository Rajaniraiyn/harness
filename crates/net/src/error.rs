use std::borrow::Cow;
use std::error::Error;
use std::fmt;
use std::io;
use std::num::NonZeroU16;

const HTTP_500: NonZeroU16 = match NonZeroU16::new(500) {
    Some(n) => n,
    None => panic!("500 is non-zero"),
};

/// Normalized networking error across OS backends.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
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
    /// Invalid request (bad URL, method, header, …).
    Invalid(String),
    /// Platform backend / feature is not available on this target.
    Unsupported(&'static str),
    /// Underlying I/O or OS error ([`io::ErrorKind`] + raw OS code preserved).
    Io(IoError),
    /// Protocol / framing error (WebSocket, SSE, etc.).
    Protocol(String),
}

/// Cloneable snapshot of an [`io::Error`]: kind, raw OS code, message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoError {
    kind: io::ErrorKind,
    raw_os_error: Option<i32>,
    message: Cow<'static, str>,
}

impl IoError {
    #[inline]
    pub fn kind(&self) -> io::ErrorKind {
        self.kind
    }

    /// Raw OS / backend code (`errno`, Win32 error, …) when known.
    #[inline]
    pub fn raw_os_error(&self) -> Option<i32> {
        self.raw_os_error
    }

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
    /// Build [`NetError::Status`] from a raw code (`0` maps to `500`).
    #[inline]
    pub const fn status(code: u16) -> Self {
        match NonZeroU16::new(code) {
            Some(c) => Self::Status(c),
            None => Self::Status(HTTP_500),
        }
    }

    /// Backend I/O failure without an OS code ([`io::ErrorKind::Other`]).
    #[inline]
    pub fn io(message: impl Into<Cow<'static, str>>) -> Self {
        Self::Io(IoError {
            kind: io::ErrorKind::Other,
            raw_os_error: None,
            message: message.into(),
        })
    }

    /// OS failure with a raw code (`errno` / Win32); kind derived from the code.
    #[inline]
    pub fn os(code: i32, context: impl Into<Cow<'static, str>>) -> Self {
        Self::Io(IoError {
            kind: io::Error::from_raw_os_error(code).kind(),
            raw_os_error: Some(code),
            message: context.into(),
        })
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
            Self::Unsupported(what) => write!(f, "unsupported: {what}"),
            Self::Io(err) => write!(f, "io error: {err}"),
            Self::Protocol(msg) => write!(f, "protocol error: {msg}"),
        }
    }
}

impl Error for NetError {}

impl From<io::Error> for NetError {
    fn from(err: io::Error) -> Self {
        if err.kind() == io::ErrorKind::TimedOut {
            return Self::Timeout;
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
            NetError::Timeout => io::ErrorKind::TimedOut,
            NetError::Cancelled => io::ErrorKind::Interrupted,
            NetError::Invalid(_) => io::ErrorKind::InvalidInput,
            NetError::Unsupported(_) => io::ErrorKind::Unsupported,
            NetError::Protocol(_) => io::ErrorKind::InvalidData,
            NetError::Io(e) => match e.raw_os_error {
                Some(code) => return io::Error::from_raw_os_error(code),
                None => e.kind,
            },
            _ => io::ErrorKind::Other,
        };
        io::Error::new(kind, err)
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
        let e = NetError::os(2, "open");
        let back: io::Error = e.into();
        assert_eq!(back.raw_os_error(), Some(2));
        assert!(matches!(
            NetError::from(io::Error::from(io::ErrorKind::TimedOut)),
            NetError::Timeout
        ));
    }
}
