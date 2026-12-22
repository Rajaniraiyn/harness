use alloc::borrow::Cow;
use alloc::string::String;

/// A type's JSON Schema, put together at compile time by the derive. Doc
/// comments become descriptions; `Vec<T>` fields are arrays.
pub trait Schema {
    /// The schema.
    const SCHEMA: &'static str;
    /// Its members, without the braces around them.
    const BODY: &'static str;
}

macro_rules! schema {
    ($($body:literal: $($ty:ty),*;)*) => {
        $($(impl Schema for $ty {
            const SCHEMA: &'static str = concat!("{", $body, "}");
            const BODY: &'static str = $body;
        })*)*
    };
}

schema! {
    "\"type\":\"string\"": String, Cow<'_, str>;
    "\"type\":\"boolean\"": bool;
    "\"type\":\"integer\",\"minimum\":0": u32, u64;
}

impl<T: Schema> Schema for Option<T> {
    const SCHEMA: &'static str = T::SCHEMA;
    const BODY: &'static str = T::BODY;
}

/// The length of `parts` in a row.
pub const fn len(parts: &[&str]) -> usize {
    let (mut n, mut i) = (0, 0);
    while i < parts.len() {
        n += parts[i].len();
        i += 1;
    }
    n
}

/// `parts` in a row.
pub const fn concat<const N: usize>(parts: &[&str]) -> [u8; N] {
    let mut out = [0; N];
    let (mut n, mut i) = (0, 0);
    while i < parts.len() {
        let part = parts[i].as_bytes();
        let mut j = 0;
        while j < part.len() {
            out[n] = part[j];
            n += 1;
            j += 1;
        }
        i += 1;
    }
    out
}
