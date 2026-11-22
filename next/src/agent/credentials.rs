//! Pluggable, per-request credential lookup.

use std::{fmt, future::Future, sync::Arc};

use net::{Text, Url};
use zeroize::Zeroizing;

use crate::agent::{BoxFuture, Error};

/// A credential value: zeroized on drop, redacted in `Debug`, no `Display`, never logged.
///
/// `Clone` copies into a new zeroizing buffer.
#[derive(Clone)]
pub struct Secret(Zeroizing<String>);

impl Secret {
    /// Wraps a credential value.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(Zeroizing::new(value.into()))
    }

    /// The value, for writing into a sensitive header.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

impl From<String> for Secret {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

/// What a lookup is for: per provider and per request (called before each model request).
#[derive(Clone, Debug)]
pub struct CredentialRequest {
    /// The provider's name.
    pub provider: &'static str,
    /// The endpoint the request goes to.
    pub endpoint: Url,
    /// The model requested.
    pub model: Text,
}

type Lookup = dyn Fn(CredentialRequest) -> BoxFuture<'static, Result<Secret, Error>> + Send + Sync;

/// The pluggable credential seam: an async lookup closure, cheap to clone.
///
/// Embedders plug OS stores, vaults, config files or a remote broker; caching is the
/// closure's choice.
#[derive(Clone)]
pub struct Credentials(Arc<Lookup>);

impl Credentials {
    /// Wraps an async lookup closure.
    ///
    /// The closure takes the [`CredentialRequest`] by value, so the future it returns may own
    /// it: `Credentials::new(|req| async move { /* uses req.model */ })`.
    pub fn new<F, Fut>(lookup: F) -> Self
    where
        F: Fn(CredentialRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Secret, Error>> + Send + 'static,
    {
        Self(Arc::new(move |request| Box::pin(lookup(request))))
    }

    /// Always yields (a copy of) `secret`.
    #[must_use]
    pub fn fixed(secret: Secret) -> Self {
        Self::new(move |_| std::future::ready(Ok(secret.clone())))
    }

    /// Reads the environment variable `var` at each lookup.
    ///
    /// A lookup fails with `Error::Credentials("variable not set")` if the variable is
    /// missing or empty, and `Error::Credentials("variable not unicode")` if it is not UTF-8.
    #[must_use]
    pub fn env(var: &'static str) -> Self {
        Self::new(move |_| {
            std::future::ready(match std::env::var(var) {
                Ok(value) if !value.is_empty() => Ok(Secret::new(value)),
                Ok(_) | Err(std::env::VarError::NotPresent) => {
                    Err(Error::Credentials("variable not set"))
                }
                Err(std::env::VarError::NotUnicode(_)) => {
                    Err(Error::Credentials("variable not unicode"))
                }
            })
        })
    }

    /// Looks up the secret for `request`.
    ///
    /// # Errors
    ///
    /// The returned future fails with whatever the lookup closure returns.
    pub fn lookup(&self, request: CredentialRequest) -> BoxFuture<'static, Result<Secret, Error>> {
        (self.0)(request)
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Credentials(..)")
    }
}

#[cfg(test)]
mod tests {
    use std::{
        pin::pin,
        task::{Context, Poll, Waker},
    };

    use super::*;

    fn ready<T>(fut: impl Future<Output = T>) -> T {
        let mut cx = Context::from_waker(Waker::noop());
        match pin!(fut).poll(&mut cx) {
            Poll::Ready(v) => v,
            Poll::Pending => panic!("future was not immediately ready"),
        }
    }

    fn request() -> CredentialRequest {
        CredentialRequest {
            provider: "test",
            endpoint: "https://example.com/".parse().expect("url"),
            model: Text::from_static("m"),
        }
    }

    #[test]
    fn debug_never_shows_the_value() {
        let secret = Secret::new("hunter2");
        assert_eq!(format!("{secret:?}"), "Secret(<redacted>)");
        let creds = Credentials::fixed(secret);
        assert_eq!(format!("{creds:?}"), "Credentials(..)");
        assert!(!format!("{:?}", ready(creds.lookup(request()))).contains("hunter2"));
    }

    #[test]
    fn fixed_and_new_lookups() {
        let fixed = Credentials::fixed(Secret::from(String::from("k1")));
        assert_eq!(
            ready(fixed.lookup(request())).expect("secret").expose(),
            "k1"
        );
        let custom = Credentials::new(|req| async move {
            Ok(Secret::new(format!("{}-{}", req.provider, &*req.model)))
        });
        assert_eq!(
            ready(Credentials::clone(&custom).lookup(request()))
                .expect("secret")
                .expose(),
            "test-m"
        );
        let failing = Credentials::new(|_| async { Err(Error::Credentials("denied")) });
        assert!(matches!(
            ready(failing.lookup(request())),
            Err(Error::Credentials("denied"))
        ));
    }

    #[test]
    fn env_missing_is_an_error() {
        let creds = Credentials::env("HARNESS_AGENT_TEST_SURELY_UNSET_VAR");
        assert!(matches!(
            ready(creds.lookup(request())),
            Err(Error::Credentials("variable not set"))
        ));
    }
}
