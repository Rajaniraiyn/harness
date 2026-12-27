//! Key and input event types shared by the decoder, the editor and the OS layer.

use alloc::string::String;
use alloc::vec::Vec;

/// Modifier bitset. `ALT` is Option on macOS; `SUPER` is Cmd/Win when the
/// terminal forwards it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Mods(pub u8);

impl Mods {
    /// No modifiers.
    pub const NONE: Mods = Mods(0);
    /// Shift.
    pub const SHIFT: Mods = Mods(1);
    /// Alt / Option / Meta.
    pub const ALT: Mods = Mods(2);
    /// Control.
    pub const CTRL: Mods = Mods(4);
    /// Super / Cmd / Win.
    pub const SUPER: Mods = Mods(8);
    /// Every defined bit.
    pub const ALL: Mods = Mods(15);

    /// No modifier set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
    /// All bits of `other` are set.
    pub const fn contains(self, other: Mods) -> bool {
        self.0 & other.0 == other.0
    }
    /// Union of both sets.
    #[must_use]
    pub const fn union(self, other: Mods) -> Mods {
        Mods(self.0 | other.0)
    }
    /// `self` without the bits of `other`.
    #[must_use]
    pub const fn without(self, other: Mods) -> Mods {
        Mods(self.0 & !other.0)
    }
    /// xterm modifier parameter `n` (1 = none): bits of `n - 1`, saturating;
    /// bits beyond Super (Hyper, Meta, locks) fold into Super / are dropped.
    pub const fn from_param(n: u32) -> Mods {
        let bits = n.saturating_sub(1);
        let mut m = (bits & 0b111) as u8;
        // 8 Super, 16 Hyper, 32 Meta: all reported as Super.
        if bits & 0b11_1000 != 0 {
            m |= Mods::SUPER.0;
        }
        Mods(m)
    }
}

impl core::ops::BitOr for Mods {
    type Output = Mods;
    fn bitor(self, rhs: Mods) -> Mods {
        self.union(rhs)
    }
}

impl core::ops::BitOrAssign for Mods {
    fn bitor_assign(&mut self, rhs: Mods) {
        *self = self.union(rhs);
    }
}

/// A key, independent of how the terminal encoded it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum KeyCode {
    /// A character. With `CTRL` it is the lowercase letter (`Ctrl+a`), with
    /// `SHIFT` alone the terminal usually already sent the shifted character.
    Char(char),
    /// Enter / Return.
    Enter,
    /// Tab (Shift+Tab is `Tab` + `SHIFT`).
    Tab,
    /// Backspace.
    Backspace,
    /// Forward delete.
    Delete,
    /// Insert.
    Insert,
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
    /// A lone Escape (after the Esc timeout, or disambiguated by kitty).
    Esc,
    /// Function key `F1..=F24`.
    F(u8),
}

/// A key press with modifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeyEvent {
    /// Which key.
    pub code: KeyCode,
    /// Which modifiers were held.
    pub mods: Mods,
}

impl KeyEvent {
    /// A key with modifiers.
    pub const fn new(code: KeyCode, mods: Mods) -> Self {
        KeyEvent { code, mods }
    }
    /// A key without modifiers.
    pub const fn plain(code: KeyCode) -> Self {
        KeyEvent {
            code,
            mods: Mods::NONE,
        }
    }
}

/// A terminal reply to a query we sent.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Report {
    /// DECRPM `CSI ? mode ; value $ y`.
    Mode {
        /// The private mode number.
        mode: u32,
        /// 0 unknown, 1 set, 2 reset, 3 permanently set, 4 permanently reset.
        value: u8,
    },
    /// DA1 `CSI ? … c` (the terminal answered; its attributes).
    Attributes(Vec<u32>),
    /// Kitty keyboard flags `CSI ? flags u`.
    KittyFlags(u32),
    /// Cursor position `CSI row ; col R` (1-based, as reported).
    CursorPosition {
        /// Row, 1-based.
        row: u32,
        /// Column, 1-based.
        col: u32,
    },
}

/// One decoded input item.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Input {
    /// A key press.
    Key(KeyEvent),
    /// Bracketed (or burst-detected) paste; line ends normalized to `\n`,
    /// valid UTF-8, no `\r`.
    Paste(String),
    /// Focus gained (`true`) or lost.
    Focus(bool),
    /// A reply to one of our queries.
    Report(Report),
}
