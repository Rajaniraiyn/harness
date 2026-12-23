//! What a terminal is told, as values: [`Seq`] is one control sequence,
//! [`Mode`] a private mode, [`Sgr`] a text attribute, [`Mark`] a shell
//! integration mark.
//!
//! One encoder serves both ways of use:
//!
//! * [`seq!`] joins sequences while compiling: what is left is a
//!   `&'static [u8]` of exactly their length, fit for a signal handler.
//! * [`Seq::write`] appends one with run-time arguments to a buffer.
//!
//! ```
//! use ansi::{Mode, Seq, seq};
//! const ON: &[u8] = seq![Seq::Set(Mode::Paste), Seq::Hide];
//! assert_eq!(ON, b"\x1b[?2004h\x1b[?25l");
//! let mut out = Vec::new();
//! Seq::Up(3).write(&mut out);
//! assert_eq!(out, b"\x1b[3A");
//! ```
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

mod size;

pub use size::Size;

use alloc::vec::Vec;

/// A private mode (`CSI ? n h` sets it, `l` resets it).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
#[repr(u16)]
pub enum Mode {
    /// The cursor shows.
    Cursor = 25,
    /// Focus changes are reported.
    Focus = 1004,
    /// Pastes come bracketed.
    Paste = 2004,
    /// Output is held back until the mode ends: a frame appears at once.
    Sync = 2026,
    /// Keys come as Windows console records (win32-input-mode).
    Win32Input = 9001,
}

/// A color.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Color {
    /// The 16 palette colors (`0..=7` normal, `8..=15` bright).
    Ansi(u8),
    /// The 256-color palette.
    Indexed(u8),
    /// Truecolor.
    Rgb(u8, u8, u8),
}

/// A text attribute.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Sgr {
    /// None at all.
    Reset,
    /// Bold.
    Bold,
    /// Dim.
    Dim,
    /// Italic.
    Italic,
    /// Underlined.
    Underline,
    /// Foreground and background swapped.
    Reverse,
    /// Foreground.
    Fg(Color),
    /// Background.
    Bg(Color),
}

/// A shell integration mark (OSC 133): terminals jump between prompts and
/// select a command's output by them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Mark {
    /// The prompt starts; a click moves the cursor within one line.
    Prompt,
    /// The prompt starts; a click moves the cursor across lines.
    PromptRows,
    /// The prompt of a further line starts.
    Continuation,
    /// What the user types starts.
    Input,
    /// The command's output starts.
    Output,
    /// The command ended, with this status if it has one.
    Done(Option<i32>),
}

/// One control sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Seq<'a> {
    /// The start of the next line.
    NewLine,
    /// The start of this line.
    Return,
    /// So many rows up (0 counts as 1, as terminals have it).
    Up(usize),
    /// So many rows down.
    Down(usize),
    /// To this column, from 1.
    Column(usize),
    /// To the top left corner.
    Home,
    /// Erase from the cursor to the end of the line.
    EraseLine,
    /// Erase from the cursor to the end of the screen.
    EraseBelow,
    /// Erase the screen.
    EraseScreen,
    /// Show the cursor.
    Show,
    /// Hide the cursor.
    Hide,
    /// Set a mode.
    Set(Mode),
    /// Reset a mode.
    Reset(Mode),
    /// Ask whether a mode is set (DECRQM).
    AskMode(Mode),
    /// Attributes for the text that follows, all in one sequence.
    Style(&'a [Sgr]),
    /// Push flags on the kitty keyboard stack.
    PushKeys(u8),
    /// Pop the kitty keyboard stack.
    PopKeys,
    /// Ask for the kitty keyboard flags.
    AskKeys,
    /// xterm's modifyOtherKeys level.
    OtherKeys(u8),
    /// Ask what the terminal is (DA1); every one answers.
    AskDevice,
    /// Ask where the cursor is.
    AskCursor,
    /// A shell integration mark.
    Mark(Mark),
}

impl Seq<'_> {
    /// Append it to `out`.
    #[inline(always)]
    #[expect(
        clippy::inline_always,
        reason = "callers name the variant: only its own encoder is left"
    )]
    pub fn write(self, out: &mut Vec<u8>) {
        let mut buf = Buf::new();
        buf.put(&self);
        out.extend_from_slice(buf.0.split_at(buf.1).0);
    }
}

/// Join sequences at compile time: a `&'static [u8]` of exactly their bytes.
#[macro_export]
macro_rules! seq {
    ($($seq:expr),+ $(,)?) => {
        const {
            const JOINED: $crate::Buf = {
                let mut buf = $crate::Buf::new();
                $(buf.put(&$seq);)+
                buf
            };
            const BYTES: [u8; JOINED.len()] = JOINED.exact();
            &BYTES as &'static [u8]
        }
    };
}

/// Room for the longest sequence, and for what one [`seq!`] joins. (Too
/// little is an error while compiling there.)
const ROOM: usize = 96;

/// Bytes being put together, by [`seq!`] and [`Seq::write`].
#[derive(Clone, Copy, Debug)]
#[doc(hidden)]
pub struct Buf([u8; ROOM], usize);

#[doc(hidden)]
#[expect(clippy::new_without_default, reason = "for the macro only")]
impl Buf {
    pub const fn new() -> Self {
        Self([0; ROOM], 0)
    }

    #[expect(clippy::len_without_is_empty, reason = "for the macro only")]
    pub const fn len(&self) -> usize {
        self.1
    }

    /// The bytes; `N` is [`len`](Self::len).
    pub const fn exact<const N: usize>(&self) -> [u8; N] {
        let mut to = [0; N];
        to.copy_from_slice(self.0.split_at(N).0);
        to
    }

    #[inline(always)]
    #[expect(clippy::inline_always, reason = "see `Seq::write`")]
    pub const fn put(&mut self, seq: &Seq<'_>) {
        match *seq {
            Seq::NewLine => self.text(b"\r\n"),
            Seq::Return => self.text(b"\r"),
            Seq::Up(n) => self.csi(b"", n, b"A"),
            Seq::Down(n) => self.csi(b"", n, b"B"),
            Seq::Column(n) => self.csi(b"", n, b"G"),
            Seq::Home => self.text(b"\x1b[H"),
            Seq::EraseLine => self.text(b"\x1b[K"),
            Seq::EraseBelow => self.text(b"\x1b[J"),
            Seq::EraseScreen => self.text(b"\x1b[2J"),
            Seq::Show => self.csi(b"?", Mode::Cursor as usize, b"h"),
            Seq::Hide => self.csi(b"?", Mode::Cursor as usize, b"l"),
            Seq::Set(mode) => self.csi(b"?", mode as usize, b"h"),
            Seq::Reset(mode) => self.csi(b"?", mode as usize, b"l"),
            Seq::AskMode(mode) => self.csi(b"?", mode as usize, b"$p"),
            Seq::Style(attributes) => self.style(attributes),
            Seq::PushKeys(flags) => self.csi(b">", flags as usize, b"u"),
            Seq::PopKeys => self.text(b"\x1b[<u"),
            Seq::AskKeys => self.text(b"\x1b[?u"),
            Seq::OtherKeys(level) => self.csi(b">4;", level as usize, b"m"),
            Seq::AskDevice => self.text(b"\x1b[c"),
            Seq::AskCursor => self.text(b"\x1b[6n"),
            Seq::Mark(mark) => self.mark(mark),
        }
    }

    const fn mark(&mut self, mark: Mark) {
        self.text(b"\x1b]133;");
        match mark {
            Mark::Prompt => self.text(b"A;cl=line"),
            Mark::PromptRows => self.text(b"A;cl=w"),
            Mark::Continuation => self.text(b"A;k=s"),
            Mark::Input => self.text(b"B"),
            Mark::Output => self.text(b"C"),
            Mark::Done(None) => self.text(b"D"),
            Mark::Done(Some(status)) => {
                self.text(if status < 0 { b"D;-" } else { b"D;" });
                self.num(status.unsigned_abs() as usize);
            }
        }
        self.text(b"\x07");
    }

    const fn style(&mut self, attributes: &[Sgr]) {
        self.text(b"\x1b[");
        let mut rest = attributes;
        while let [first, more @ ..] = rest {
            match *first {
                Sgr::Reset => self.text(b"0"),
                Sgr::Bold => self.text(b"1"),
                Sgr::Dim => self.text(b"2"),
                Sgr::Italic => self.text(b"3"),
                Sgr::Underline => self.text(b"4"),
                Sgr::Reverse => self.text(b"7"),
                Sgr::Fg(color) => self.color(color, 0),
                Sgr::Bg(color) => self.color(color, 10),
            }
            if !more.is_empty() {
                self.text(b";");
            }
            rest = more;
        }
        self.text(b"m");
    }

    /// `ground` is what a background's codes are ahead of a foreground's.
    const fn color(&mut self, color: Color, ground: usize) {
        match color {
            Color::Ansi(n @ 0..8) => self.num(30 + ground + n as usize),
            Color::Ansi(n @ 8..16) => self.num(90 - 8 + ground + n as usize),
            Color::Ansi(n) | Color::Indexed(n) => {
                self.num(38 + ground);
                self.text(b";5;");
                self.num(n as usize);
            }
            Color::Rgb(r, g, b) => {
                self.num(38 + ground);
                self.text(b";2;");
                self.num(r as usize);
                self.text(b";");
                self.num(g as usize);
                self.text(b";");
                self.num(b as usize);
            }
        }
    }

    /// `CSI <lead> <n> <end>`.
    const fn csi(&mut self, lead: &[u8], n: usize, end: &[u8]) {
        self.text(b"\x1b[");
        self.text(lead);
        self.num(n);
        self.text(end);
    }

    const fn text(&mut self, bytes: &[u8]) {
        let (_, free) = self.0.split_at_mut(self.1);
        free.split_at_mut(bytes.len()).0.copy_from_slice(bytes);
        self.1 += bytes.len();
    }

    const fn num(&mut self, mut n: usize) {
        let mut digits = [0; 20];
        let mut at = digits.len();
        loop {
            at -= 1;
            digits[at] = b'0' + (n % 10) as u8;
            n /= 10;
            if n == 0 {
                break;
            }
        }
        self.text(digits.split_at(at).1);
    }
}

#[cfg(test)]
mod tests {
    use super::{Color, Mark, Mode, Seq, Sgr};
    use alloc::vec::Vec;

    fn wrote(seq: Seq<'_>) -> Vec<u8> {
        let mut out = b"x".to_vec();
        seq.write(&mut out);
        assert_eq!(out.remove(0), b'x', "appended");
        out
    }

    /// Against the bytes the standards name, spelled out once, here.
    #[test]
    fn sequences() {
        let style = [
            Sgr::Reset,
            Sgr::Bold,
            Sgr::Dim,
            Sgr::Italic,
            Sgr::Underline,
            Sgr::Reverse,
        ];
        for (seq, bytes) in [
            (Seq::NewLine, "\r\n"),
            (Seq::Return, "\r"),
            (Seq::Up(12), "\x1b[12A"),
            (Seq::Down(1), "\x1b[1B"),
            (Seq::Column(300), "\x1b[300G"),
            (Seq::Home, "\x1b[H"),
            (Seq::EraseLine, "\x1b[K"),
            (Seq::EraseBelow, "\x1b[J"),
            (Seq::EraseScreen, "\x1b[2J"),
            (Seq::Show, "\x1b[?25h"),
            (Seq::Hide, "\x1b[?25l"),
            (Seq::Set(Mode::Sync), "\x1b[?2026h"),
            (Seq::Reset(Mode::Focus), "\x1b[?1004l"),
            (Seq::AskMode(Mode::Win32Input), "\x1b[?9001$p"),
            (Seq::PushKeys(1), "\x1b[>1u"),
            (Seq::PopKeys, "\x1b[<u"),
            (Seq::AskKeys, "\x1b[?u"),
            (Seq::OtherKeys(2), "\x1b[>4;2m"),
            (Seq::AskDevice, "\x1b[c"),
            (Seq::AskCursor, "\x1b[6n"),
            (Seq::Style(&style), "\x1b[0;1;2;3;4;7m"),
            (Seq::Style(&[]), "\x1b[m"),
            (Seq::Mark(Mark::Prompt), "\x1b]133;A;cl=line\x07"),
            (Seq::Mark(Mark::PromptRows), "\x1b]133;A;cl=w\x07"),
            (Seq::Mark(Mark::Continuation), "\x1b]133;A;k=s\x07"),
            (Seq::Mark(Mark::Input), "\x1b]133;B\x07"),
            (Seq::Mark(Mark::Output), "\x1b]133;C\x07"),
            (Seq::Mark(Mark::Done(None)), "\x1b]133;D\x07"),
            (Seq::Mark(Mark::Done(Some(0))), "\x1b]133;D;0\x07"),
            (
                Seq::Mark(Mark::Done(Some(i32::MIN))),
                "\x1b]133;D;-2147483648\x07",
            ),
        ] {
            assert_eq!(wrote(seq), bytes.as_bytes(), "{seq:?}");
        }
    }

    #[test]
    fn colors() {
        for (color, fg, bg) in [
            (Color::Ansi(0), "30", "40"),
            (Color::Ansi(7), "37", "47"),
            (Color::Ansi(8), "90", "100"),
            (Color::Ansi(15), "97", "107"),
            (Color::Ansi(16), "38;5;16", "48;5;16"),
            (Color::Indexed(3), "38;5;3", "48;5;3"),
            (Color::Rgb(1, 22, 255), "38;2;1;22;255", "48;2;1;22;255"),
        ] {
            let both = alloc::format!("\x1b[{fg};{bg}m");
            let got = wrote(Seq::Style(&[Sgr::Fg(color), Sgr::Bg(color)]));
            assert_eq!(got, both.as_bytes());
        }
    }

    #[test]
    fn the_longest_have_room() {
        let white = Color::Rgb(255, 255, 255);
        let all = [
            Sgr::Reset,
            Sgr::Bold,
            Sgr::Dim,
            Sgr::Italic,
            Sgr::Underline,
            Sgr::Reverse,
            Sgr::Fg(white),
            Sgr::Bg(white),
        ];
        assert!(wrote(Seq::Style(&all)).len() < super::ROOM);
        assert_eq!(wrote(Seq::Up(usize::MAX)).len(), 23);
    }

    #[test]
    fn joined_while_compiling() {
        const JOINED: &[u8] = seq![
            Seq::Set(Mode::Paste),
            Seq::Style(&[Sgr::Bold, Sgr::Fg(Color::Ansi(6))]),
        ];
        assert_eq!(JOINED, b"\x1b[?2004h\x1b[1;36m");
    }
}
