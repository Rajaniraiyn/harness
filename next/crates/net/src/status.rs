//! HTTP status code.

use std::{fmt, num::NonZeroU16};

use crate::error::{Error, Kind};

/// An HTTP status code, `100..=999` by construction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Status(NonZeroU16);

impl Status {
    /// The numeric code.
    pub const fn get(self) -> u16 {
        self.0.get()
    }

    /// Whether the code is `2xx`.
    pub const fn is_success(self) -> bool {
        self.get() / 100 == 2
    }

    /// Whether the code is `3xx`.
    pub const fn is_redirect(self) -> bool {
        self.get() / 100 == 3
    }
}

impl TryFrom<u16> for Status {
    type Error = Error;

    /// # Errors
    /// [`Kind::Invalid`] when `code` is outside `100..=999`.
    fn try_from(code: u16) -> Result<Self, Error> {
        match NonZeroU16::new(code) {
            Some(n) if (100..=999).contains(&code) => Ok(Self(n)),
            _ => Err(Error::new(Kind::Invalid, "status")),
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_and_classes() {
        assert!(
            Status::try_from(99).is_err()
                && Status::try_from(1000).is_err()
                && Status::try_from(0).is_err()
        );
        let ok = Status::try_from(204).unwrap();
        assert!(ok.is_success() && !ok.is_redirect());
        assert!(Status::try_from(302).unwrap().is_redirect());
        assert_eq!(Status::try_from(999).unwrap().get(), 999);
        assert_eq!(ok.to_string(), "204");
        assert_eq!(size_of::<Option<Status>>(), 2);
    }
}
