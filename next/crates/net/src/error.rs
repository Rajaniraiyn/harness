//! The one error type: `Copy`, allocation-free, structured.

use std::{fmt, io};

/// A network error: what went wrong, the native code if any, and a static context label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Error {
    /// The failure class.
    pub kind: Kind,
    /// The native error code, or [`Code::None`].
    pub code: Code,
    /// A static label naming the operation or input, e.g. `"websocket"`.
    pub ctx: &'static str,
}

/// The failure class of an [`Error`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Kind {
    /// A caller-supplied value (URL, header, method, ...) is invalid.
    Invalid,
    /// Name resolution failed.
    Dns,
    /// The connection could not be established.
    Connect,
    /// The TLS handshake or certificate validation failed.
    Tls,
    /// A deadline passed in the given phase.
    Timeout(Phase),
    /// The redirect limit was exceeded.
    TooManyRedirects,
    /// The peer violated the protocol, or a body disagreed with its declared length.
    Protocol,
    /// A body exceeded the configured limit.
    BodyLimit,
    /// The operation was cancelled.
    Cancelled,
    /// The platform or transport does not support the operation.
    Unsupported,
    /// Any other I/O failure.
    Io,
}

/// The phase a timeout fired in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "SPEC §C.2 freezes Phase as Head | Idle"
)]
pub enum Phase {
    /// Waiting for the response head.
    Head,
    /// Waiting for the next body chunk or message.
    Idle,
}

/// A native error code, tagged by the stack that produced it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Code {
    /// No native code.
    None,
    /// A POSIX `errno` or Win32 error.
    Os(i32),
    /// A WinHTTP `ERROR_WINHTTP_*` code.
    WinHttp(u32),
    /// A libcurl `CURLcode`.
    Curl(i32),
    /// An `NSURLError` code.
    NsUrl(i32),
    /// An Android HttpEngine error code.
    Android(i32),
}

impl Error {
    /// An error of `kind` with a static context and no native code.
    pub(crate) const fn new(kind: Kind, ctx: &'static str) -> Self {
        Self {
            kind,
            code: Code::None,
            ctx,
        }
    }

    /// This error with a native code attached.
    #[cfg_attr(
        not(any(test, windows, target_os = "linux", target_os = "android")),
        expect(
            dead_code,
            reason = "the Apple (U8) and Android (U7) stacks attach no native code yet"
        )
    )]
    pub(crate) const fn with_code(self, code: Code) -> Self {
        Self { code, ..self }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Invalid => "invalid",
            Self::Dns => "dns",
            Self::Connect => "connect",
            Self::Tls => "tls",
            Self::Timeout(Phase::Head) => "timeout (head)",
            Self::Timeout(Phase::Idle) => "timeout (idle)",
            Self::TooManyRedirects => "too many redirects",
            Self::Protocol => "protocol",
            Self::BodyLimit => "body limit",
            Self::Cancelled => "cancelled",
            Self::Unsupported => "unsupported",
            Self::Io => "io",
        })
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => Ok(()),
            Self::Os(c) => write!(f, "os {c}"),
            Self::WinHttp(c) => write!(f, "winhttp {c}"),
            Self::Curl(c) => write!(f, "curl {c}"),
            Self::NsUrl(c) => write!(f, "nsurl {c}"),
            Self::Android(c) => write!(f, "android {c}"),
        }
    }
}

impl fmt::Display for Error {
    /// `"<kind>: <ctx>"`, then `" (<code>)"` when a native code is present.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.kind)?;
        if !self.ctx.is_empty() {
            write!(f, ": {}", self.ctx)?;
        }
        if self.code != Code::None {
            write!(f, " ({})", self.code)?;
        }
        Ok(())
    }
}

impl std::error::Error for Error {}

impl From<Error> for io::Error {
    fn from(err: Error) -> Self {
        let kind = match err.kind {
            Kind::Timeout(_) => io::ErrorKind::TimedOut,
            Kind::Connect => io::ErrorKind::ConnectionRefused,
            Kind::Cancelled => io::ErrorKind::Interrupted,
            Kind::Unsupported => io::ErrorKind::Unsupported,
            Kind::Invalid => io::ErrorKind::InvalidInput,
            Kind::BodyLimit | Kind::Protocol => io::ErrorKind::InvalidData,
            _ => io::ErrorKind::Other,
        };
        io::Error::new(kind, err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_small_and_thread_safe() {
        fn ok<T: Send + Sync + 'static>() {}
        // 16 (ctx) + 8 (Code: a tag and a 32-bit payload) + 2 (Kind), padded: 32.
        assert!(
            size_of::<Error>() <= 32,
            "net::Error stays two words and a half"
        );
        ok::<Error>();
    }

    #[test]
    fn display_forms() {
        let e = Error::new(Kind::Timeout(Phase::Head), "websocket");
        assert_eq!(e.to_string(), "timeout (head): websocket");
        let e = Error::new(Kind::Connect, "").with_code(Code::WinHttp(12029));
        assert_eq!(e.to_string(), "connect (winhttp 12029)");
        let e = Error::new(Kind::Dns, "host").with_code(Code::Curl(6));
        assert_eq!(e.to_string(), "dns: host (curl 6)");
    }

    #[test]
    fn io_mapping_keeps_the_error() {
        let io: io::Error = Error::new(Kind::Timeout(Phase::Idle), "body").into();
        assert_eq!(io.kind(), io::ErrorKind::TimedOut);
        let inner = io
            .get_ref()
            .and_then(|e| e.downcast_ref::<Error>())
            .copied();
        assert_eq!(inner, Some(Error::new(Kind::Timeout(Phase::Idle), "body")));
        assert_eq!(
            io::Error::from(Error::new(Kind::Protocol, "")).kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            io::Error::from(Error::new(Kind::Tls, "")).kind(),
            io::ErrorKind::Other
        );
    }
}
