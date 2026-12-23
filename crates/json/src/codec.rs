use alloc::borrow::Cow;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::NumBuffer;

use crate::read::{Error, Reader};
use crate::write::Writer;

/// Written as one JSON value.
pub trait Encode {
    /// Append the value.
    fn encode(&self, w: &mut Writer);
}

/// Read from one JSON value, borrowing from its text where possible.
pub trait Decode<'a>: Sized {
    /// Take the value that is next.
    ///
    /// # Errors
    /// Something else is there, or the text is malformed.
    fn decode(r: &mut Reader<'a>) -> Result<Self, Error>;
}

/// `value` as a document.
pub fn encode(value: &(impl Encode + ?Sized)) -> String {
    // (Most are small, and sent as they come: not to grow each time.)
    let mut w = Writer::with_capacity(256);
    value.encode(&mut w);
    w.finish()
}

/// Read a whole document.
///
/// # Errors
/// It is malformed, or not a `T`.
pub fn decode<'a, T: Decode<'a>>(text: &'a str) -> Result<T, Error> {
    let mut r = Reader::new(text);
    let value = T::decode(&mut r)?;
    r.end()?;
    Ok(value)
}

/// Some value's own text, checked and nothing more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Raw<'a>(&'a str);

impl<'a> Raw<'a> {
    /// Text known to be one JSON value (a derived schema, something decoded
    /// before): not checked, and written as it is.
    pub const fn trusted(text: &'a str) -> Self {
        Self(text)
    }

    /// The text.
    pub fn text(self) -> &'a str {
        self.0
    }

    /// Read it.
    ///
    /// # Errors
    /// It is not a `T`.
    pub fn decode<T: Decode<'a>>(self) -> Result<T, Error> {
        decode(self.0)
    }
}

impl<'a> Decode<'a> for Raw<'a> {
    fn decode(r: &mut Reader<'a>) -> Result<Self, Error> {
        r.skip().map(Self)
    }
}

impl Encode for Raw<'_> {
    fn encode(&self, w: &mut Writer) {
        w.raw(self.0);
    }
}

/// Writes a value with a closure: a list without collecting it first.
#[derive(Clone, Copy, Debug)]
pub struct With<F>(pub F);

impl<F: Fn(&mut Writer)> Encode for With<F> {
    fn encode(&self, w: &mut Writer) {
        w.comma();
        self.0(w);
    }
}

impl<T: Encode + ?Sized> Encode for &T {
    fn encode(&self, w: &mut Writer) {
        (**self).encode(w);
    }
}

impl Encode for str {
    fn encode(&self, w: &mut Writer) {
        w.string(self);
    }
}

impl Encode for String {
    fn encode(&self, w: &mut Writer) {
        w.string(self);
    }
}

impl Encode for Cow<'_, str> {
    fn encode(&self, w: &mut Writer) {
        w.string(self);
    }
}

impl<'a> Decode<'a> for Cow<'a, str> {
    fn decode(r: &mut Reader<'a>) -> Result<Self, Error> {
        r.string()
    }
}

impl<'a> Decode<'a> for String {
    fn decode(r: &mut Reader<'a>) -> Result<Self, Error> {
        r.string().map(Cow::into_owned)
    }
}

impl Encode for bool {
    fn encode(&self, w: &mut Writer) {
        w.raw(if *self { "true" } else { "false" });
    }
}

impl<'a> Decode<'a> for bool {
    fn decode(r: &mut Reader<'a>) -> Result<Self, Error> {
        if r.word("true") {
            Ok(true)
        } else if r.word("false") {
            Ok(false)
        } else {
            r.fail("expected true or false")
        }
    }
}

impl Encode for u64 {
    fn encode(&self, w: &mut Writer) {
        w.raw(self.format_into(&mut NumBuffer::new()));
    }
}

impl<'a> Decode<'a> for u64 {
    fn decode(r: &mut Reader<'a>) -> Result<Self, Error> {
        let at = *r;
        r.number()?
            .parse()
            .or_else(|_| at.fail("expected a whole number"))
    }
}

/// (Like `u64`.)
impl Encode for usize {
    fn encode(&self, w: &mut Writer) {
        (*self as u64).encode(w);
    }
}

impl<'a> Decode<'a> for usize {
    fn decode(r: &mut Reader<'a>) -> Result<Self, Error> {
        let at = *r;
        let n = u64::decode(r)?;
        n.try_into()
            .or_else(|_| at.fail("expected a smaller number"))
    }
}

impl<T: Encode> Encode for Option<T> {
    fn encode(&self, w: &mut Writer) {
        match self {
            Some(v) => v.encode(w),
            None => w.raw("null"),
        }
    }
}

impl<'a, T: Decode<'a>> Decode<'a> for Option<T> {
    fn decode(r: &mut Reader<'a>) -> Result<Self, Error> {
        if r.word("null") {
            return Ok(None);
        }
        T::decode(r).map(Some)
    }
}

impl<T: Encode> Encode for [T] {
    fn encode(&self, w: &mut Writer) {
        w.comma();
        w.lit("[");
        for v in self {
            v.encode(w);
        }
        w.lit("]");
    }
}

impl<T: Encode, const N: usize> Encode for [T; N] {
    fn encode(&self, w: &mut Writer) {
        self.as_slice().encode(w);
    }
}

impl<T: Encode> Encode for Vec<T> {
    fn encode(&self, w: &mut Writer) {
        self.as_slice().encode(w);
    }
}

impl<'a, T: Decode<'a>> Decode<'a> for Vec<T> {
    fn decode(r: &mut Reader<'a>) -> Result<Self, Error> {
        let mut out = Self::new();
        r.open(b'[')?;
        while r.item()? {
            out.push(T::decode(r)?);
        }
        Ok(out)
    }
}
