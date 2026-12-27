use core::num::NonZeroU16;

/// How large a terminal is, in cells. There is no size 0: what a terminal
/// does not say is settled where it is asked ([`Size::new`]), so whoever
/// divides by a width need not look again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[expect(clippy::exhaustive_structs, reason = "both, and nothing else")]
pub struct Size {
    /// Columns.
    pub cols: NonZeroU16,
    /// Rows.
    pub rows: NonZeroU16,
}

impl Size {
    /// What a terminal is taken to be when it does not say (a serial line, a
    /// pty nobody sized): the classic 80×24.
    pub const FALLBACK: Self = {
        let (Some(cols), Some(rows)) = (NonZeroU16::new(80), NonZeroU16::new(24)) else {
            panic!("neither is 0")
        };
        Self { cols, rows }
    };

    /// `cols × rows` as a terminal reports them: 0 is what it does not know,
    /// and taken from [`Self::FALLBACK`].
    pub const fn new(cols: u16, rows: u16) -> Self {
        Self {
            cols: match NonZeroU16::new(cols) {
                Some(n) => n,
                None => Self::FALLBACK.cols,
            },
            rows: match NonZeroU16::new(rows) {
                Some(n) => n,
                None => Self::FALLBACK.rows,
            },
        }
    }
}
