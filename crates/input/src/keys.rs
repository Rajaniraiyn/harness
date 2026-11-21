//! Key events, as produced by the platform decoders.

/// Modifier bits held with a key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Mods(u8);

impl Mods {
    /// No modifiers.
    pub const NONE: Self = Self(0);
    /// Shift (folded into the character for printable keys).
    pub const SHIFT: Self = Self(1 << 0);
    /// Option on macOS, Alt elsewhere.
    pub const ALT: Self = Self(1 << 1);
    /// Control.
    pub const CTRL: Self = Self(1 << 2);
    /// Cmd / Win — only when the terminal forwards it.
    pub const SUPER: Self = Self(1 << 3);

    /// Raw modifier bits.
    #[inline]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// True when no modifier is held.
    pub const fn is_empty(self) -> bool {
        self.bits() == 0
    }

    /// True when every bit of `other` is held.
    pub const fn contains(self, other: Self) -> bool {
        self.bits() & other.bits() == other.bits()
    }

    /// The modifiers of `table` whose flag bits are set in `flags` (a
    /// platform's modifier word).
    pub(crate) fn from_flags<const N: usize>(flags: u32, table: [(u32, Self); N]) -> Self {
        table
            .into_iter()
            .filter(|&(bit, _)| flags & bit != 0)
            .fold(Self::NONE, |m, (_, b)| m | b)
    }

    /// Both sets of modifiers.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.bits() | other.bits())
    }
}

impl From<u8> for Mods {
    #[inline]
    fn from(bits: u8) -> Self {
        Self(bits)
    }
}

impl From<Mods> for u8 {
    #[inline]
    fn from(m: Mods) -> Self {
        m.bits()
    }
}

impl std::ops::BitOr for Mods {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        self.union(rhs)
    }
}

impl std::ops::BitOrAssign for Mods {
    fn bitor_assign(&mut self, rhs: Self) {
        *self = self.union(rhs);
    }
}

/// Which key was pressed.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum KeyCode {
    /// A character. With [`Mods::CTRL`] this is the lowercase letter (`Ctrl+A` → `'a'`).
    Char(char),
    /// Return / Enter.
    Enter,
    /// Tab (Shift+Tab is `Tab` with [`Mods::SHIFT`]).
    Tab,
    /// Backspace (delete left).
    Backspace,
    /// Forward delete.
    Delete,
    /// Arrow left.
    Left,
    /// Arrow right.
    Right,
    /// Arrow up.
    Up,
    /// Arrow down.
    Down,
    /// Page up.
    PageUp,
    /// Page down.
    PageDown,
    /// Home.
    Home,
    /// End.
    End,
    /// A lone Escape (not the start of a sequence).
    Esc,
    /// Pasted text (bracketed paste, or a burst of console input on Windows).
    /// Line endings are normalized to `\n`.
    Paste(String),
}

/// One decoded key press.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct KeyEvent {
    /// The key.
    pub code: KeyCode,
    /// Modifiers held with it.
    pub mods: Mods,
}

impl KeyEvent {
    /// A key with modifiers.
    pub const fn new(code: KeyCode, mods: Mods) -> Self {
        Self { code, mods }
    }
}

impl From<KeyCode> for KeyEvent {
    #[inline]
    fn from(code: KeyCode) -> Self {
        Self::new(code, Mods::NONE)
    }
}
