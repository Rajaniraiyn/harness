//! How a message is written: by position. Both sides are this program, so
//! what is what is settled when it is compiled: no names, nothing to escape,
//! nothing to look up. A type has one way to be written, and [`wire!`] does
//! not compile unless it lists all there is of it.

/// Written and read by position.
pub trait Wire: Sized {
    /// Append it.
    fn put(&self, out: &mut Vec<u8>);

    /// Take one off the front; `None` if there is none.
    fn take(from: &mut &[u8]) -> Option<Self>;
}

/// `message`, to send it [to many](crate::Link::send_written).
pub fn written(message: &impl Wire) -> Vec<u8> {
    let mut out = Vec::new();
    message.put(&mut out);
    out
}

/// `message` alone, and all of it.
pub(crate) fn read<T: Wire>(mut message: &[u8]) -> Option<T> {
    let value = T::take(&mut message)?;
    message.is_empty().then_some(value)
}

impl Wire for u8 {
    fn put(&self, out: &mut Vec<u8>) {
        out.push(*self);
    }

    fn take(from: &mut &[u8]) -> Option<Self> {
        from.split_off_first().copied()
    }
}

impl Wire for u64 {
    fn put(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.to_le_bytes());
    }

    fn take(from: &mut &[u8]) -> Option<Self> {
        let (bytes, rest) = from.split_first_chunk()?;
        *from = rest;
        Some(Self::from_le_bytes(*bytes))
    }
}

/// (Like `u64`.)
impl Wire for usize {
    fn put(&self, out: &mut Vec<u8>) {
        (*self as u64).put(out);
    }

    fn take(from: &mut &[u8]) -> Option<Self> {
        u64::take(from)?.try_into().ok()
    }
}

impl Wire for bool {
    fn put(&self, out: &mut Vec<u8>) {
        u8::from(*self).put(out);
    }

    fn take(from: &mut &[u8]) -> Option<Self> {
        match u8::take(from)? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
}

impl Wire for String {
    fn put(&self, out: &mut Vec<u8>) {
        self.len().put(out);
        out.extend_from_slice(self.as_bytes());
    }

    fn take(from: &mut &[u8]) -> Option<Self> {
        let len = usize::take(from)?;
        let text = str::from_utf8(from.split_off(..len)?).ok()?;
        Some(text.to_owned())
    }
}

impl<T: Wire> Wire for Option<T> {
    fn put(&self, out: &mut Vec<u8>) {
        self.is_some().put(out);
        if let Some(value) = self {
            value.put(out);
        }
    }

    fn take(from: &mut &[u8]) -> Option<Self> {
        Some(if bool::take(from)? {
            Some(T::take(from)?)
        } else {
            None
        })
    }
}

impl<T: Wire> Wire for Vec<T> {
    fn put(&self, out: &mut Vec<u8>) {
        self.len().put(out);
        for value in self {
            value.put(out);
        }
    }

    fn take(from: &mut &[u8]) -> Option<Self> {
        // (Not trusted to be that many: each takes at least a byte.)
        let len = usize::take(from)?;
        let mut out = Self::with_capacity(len.min(from.len() / size_of::<T>().max(1)));
        for _ in 0..len {
            out.push(T::take(from)?);
        }
        Some(out)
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

            fn take(from: &mut &[u8]) -> Option<Self> {
                Some(Self { $($field: $crate::wire::Wire::take(from)?),* })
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
            fn take(from: &mut &[u8]) -> Option<Self> {
                $(
                    const $variant: u8 = $tag::$variant as u8;
                )*
                Some(match u8::take(from)? {
                    $($variant => Self::$variant {
                        $($field: $crate::wire::Wire::take(from)?),*
                    },)*
                    _ => return None,
                })
            }
        }
    };
}
pub(crate) use wire;
