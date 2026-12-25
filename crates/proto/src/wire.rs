//! How a message is written: by position. Both sides are this program, so
//! what is what is settled when it is compiled: no names, nothing to escape,
//! nothing to look up. A type has one way to be written, and [`wire!`] does
//! not compile unless it lists all there is of it.

/// What is left to read of a message. Once it is not what was expected,
/// nothing more is in it, and what it made of that is of no use
/// ([`read`]): only the end asks, not each step.
#[derive(Debug)]
pub struct Rest<'a> {
    bytes: &'a [u8],
    bad: bool,
}

impl<'a> Rest<'a> {
    pub(crate) fn fail(&mut self) {
        *self = Self {
            bytes: &[],
            bad: true,
        };
    }

    fn split(&mut self, len: usize) -> &'a [u8] {
        if let Some(bytes) = self.bytes.split_off(..len) {
            return bytes;
        }
        self.fail();
        &[]
    }
}

/// Written and read by position.
pub trait Wire: Sized {
    /// Append it.
    fn put(&self, out: &mut Vec<u8>);

    /// Take one off the front; anything, if there is none.
    fn take(from: &mut Rest<'_>) -> Self;
}

/// `message`, to send it [to many](crate::Link::send_written).
pub fn written(message: &impl Wire) -> Vec<u8> {
    let mut out = Vec::new();
    message.put(&mut out);
    out
}

/// `message` alone, and all of it.
pub(crate) fn read<T: Wire>(message: &[u8]) -> Option<T> {
    let mut rest = Rest {
        bytes: message,
        bad: false,
    };
    let value = T::take(&mut rest);
    (!rest.bad && rest.bytes.is_empty()).then_some(value)
}

impl Wire for u8 {
    fn put(&self, out: &mut Vec<u8>) {
        out.push(*self);
    }

    fn take(from: &mut Rest<'_>) -> Self {
        from.split(1).first().copied().unwrap_or(0)
    }
}

impl Wire for u64 {
    fn put(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.to_le_bytes());
    }

    fn take(from: &mut Rest<'_>) -> Self {
        let bytes = from.split(8).first_chunk();
        bytes.map_or(0, |bytes| Self::from_le_bytes(*bytes))
    }
}

/// (Like `u64`.)
impl Wire for usize {
    fn put(&self, out: &mut Vec<u8>) {
        (*self as u64).put(out);
    }

    fn take(from: &mut Rest<'_>) -> Self {
        u64::take(from).try_into().unwrap_or_else(|_| {
            from.fail();
            0
        })
    }
}

impl Wire for bool {
    fn put(&self, out: &mut Vec<u8>) {
        u8::from(*self).put(out);
    }

    fn take(from: &mut Rest<'_>) -> Self {
        let byte = u8::take(from);
        if byte > 1 {
            from.fail();
        }
        byte == 1
    }
}

impl Wire for String {
    fn put(&self, out: &mut Vec<u8>) {
        self.len().put(out);
        out.extend_from_slice(self.as_bytes());
    }

    fn take(from: &mut Rest<'_>) -> Self {
        let len = usize::take(from);
        let Ok(text) = str::from_utf8(from.split(len)) else {
            from.fail();
            return Self::new();
        };
        text.to_owned()
    }
}

impl<T: Wire> Wire for Option<T> {
    fn put(&self, out: &mut Vec<u8>) {
        self.is_some().put(out);
        if let Some(value) = self {
            value.put(out);
        }
    }

    fn take(from: &mut Rest<'_>) -> Self {
        bool::take(from).then(|| T::take(from))
    }
}

impl<T: Wire> Wire for Vec<T> {
    fn put(&self, out: &mut Vec<u8>) {
        self.len().put(out);
        for value in self {
            value.put(out);
        }
    }

    fn take(from: &mut Rest<'_>) -> Self {
        // (Not trusted to be that many: each takes at least a byte.)
        let len = usize::take(from);
        let mut out = Self::with_capacity(len.min(from.bytes.len() / size_of::<T>().max(1)));
        while out.len() < len && !from.bad {
            out.push(T::take(from));
        }
        out
    }
}

/// [`Wire`] for a struct, its fields in this order; or for an enum, whose
/// variants are numbered in this order, by an enum of the name given.
macro_rules! wire {
    (struct $name:ident { $($field:ident),* }) => {
        impl $crate::wire::Wire for $name {
            fn put(&self, out: &mut Vec<u8>) {
                let Self { $($field),* } = self;
                $($field.put(out);)*
            }

            fn take(from: &mut $crate::wire::Rest<'_>) -> Self {
                Self { $($field: $crate::wire::Wire::take(from)),* }
            }
        }
    };
    (enum $name:ident as $tag:ident { $($variant:ident { $($field:ident),* }),* }) => {
        #[derive(Clone, Copy)]
        #[repr(u8)]
        enum $tag { $($variant),* }

        impl $crate::wire::Wire for $name {
            fn put(&self, out: &mut Vec<u8>) {
                match self {
                    $(Self::$variant { $($field),* } => {
                        out.push($tag::$variant as u8);
                        $($field.put(out);)*
                    })*
                }
            }

            #[expect(non_upper_case_globals, reason = "the variants' numbers")]
            fn take(from: &mut $crate::wire::Rest<'_>) -> Self {
                $(
                    const $variant: u8 = $tag::$variant as u8;
                )*
                match u8::take(from) {
                    $($variant => Self::$variant {
                        $($field: $crate::wire::Wire::take(from)),*
                    },)*
                    _ => {
                        from.fail();
                        Self::take(from)
                    }
                }
            }
        }
    };
}
pub(crate) use wire;
