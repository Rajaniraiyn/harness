//! The byte-level parser: UTF-8, C0 controls, ESC, CSI, OSC and string
//! sequences (DCS/SOS/PM/APC). State survives across `feed` calls, so any
//! chunking gives the same result. Buffers are bounded.

use crate::{Color, KITTY_STACK, Mark, Screen, Style};
use alloc::borrow::ToOwned as _;
use alloc::string::String;
use alloc::vec::Vec;

/// Parameters kept per CSI (more are ignored and the sequence is logged).
const MAX_PARAMS: usize = 32;
/// OSC payload bytes kept (the rest is swallowed).
const MAX_OSC: usize = 4096;
/// Raw bytes kept of a sequence for the unknown log.
const MAX_RAW: usize = crate::UNKNOWN_BYTES;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Ground,
    Utf8,
    Esc,
    EscInter,
    Csi,
    Osc,
    OscEsc,
    /// DCS, SOS, PM, APC: swallowed until ST.
    Str,
    StrEsc,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Parser {
    state: State,
    utf8: [u8; 4],
    utf8_len: u8,
    utf8_need: u8,
    vals: [u16; MAX_PARAMS],
    /// `sub[i]`: parameter `i` followed a `:` (an SGR sub-parameter).
    sub: [bool; MAX_PARAMS],
    n: usize,
    /// A digit or separator was seen (so there is at least one parameter).
    any: bool,
    next_sub: bool,
    private: u8,
    inter: u8,
    invalid: bool,
    raw: Vec<u8>,
    osc: Vec<u8>,
}

impl Parser {
    pub(crate) fn check(&self) {
        assert!(self.n <= MAX_PARAMS, "params bounded");
        assert!(
            self.raw.len() <= MAX_RAW && self.osc.len() <= MAX_OSC,
            "buffers bounded"
        );
        assert!(
            usize::from(self.utf8_len) <= 4 && self.utf8_need <= 3,
            "utf-8 state bounded"
        );
    }

    fn begin(&mut self, state: State, first: &[u8]) {
        self.state = state;
        self.vals = [0; MAX_PARAMS];
        self.sub = [false; MAX_PARAMS];
        self.n = 0;
        self.any = false;
        self.next_sub = false;
        self.private = 0;
        self.inter = 0;
        self.invalid = false;
        self.raw.clear();
        self.raw.extend_from_slice(first);
        self.osc.clear();
    }

    fn raw(&mut self, b: u8) {
        if self.raw.len() < MAX_RAW {
            self.raw.push(b);
        }
    }

    fn digit(&mut self, d: u8) {
        self.any = true;
        if self.n >= MAX_PARAMS {
            self.invalid = true;
            return;
        }
        let v = &mut self.vals[self.n];
        *v = v.saturating_mul(10).saturating_add(u16::from(d - b'0'));
        self.sub[self.n] = self.next_sub;
    }

    fn separator(&mut self, colon: bool) {
        if self.n < MAX_PARAMS {
            self.sub[self.n] = self.next_sub;
        }
        self.any = true;
        self.n += 1;
        if self.n > MAX_PARAMS {
            self.n = MAX_PARAMS;
            self.invalid = true;
        }
        self.next_sub = colon;
    }

    /// Close the parameter list at the final byte.
    fn finish_params(&mut self) {
        if self.any && self.n < MAX_PARAMS {
            self.sub[self.n] = self.next_sub;
            self.n += 1;
        }
    }

    /// Parameter `i` (0 when missing or empty).
    fn get(&self, i: usize) -> u16 {
        if i < self.n { self.vals[i] } else { 0 }
    }

    /// Parameter `i` with 0/missing meaning `1` (counts and positions).
    fn count(&self, i: usize) -> usize {
        usize::from(self.get(i).max(1))
    }
}

impl Screen {
    pub(crate) fn byte(&mut self, b: u8) {
        match self.p.state {
            State::Ground => self.ground(b),
            State::Utf8 => self.utf8(b),
            State::Esc => self.esc(b),
            State::EscInter => match b {
                0x18 | 0x1a => self.p.state = State::Ground,
                0x1b => self.p.begin(State::Esc, &[0x1b]),
                0x00..=0x1f => self.control(b),
                0x20..=0x2f => self.p.raw(b),
                // Charset designations, DECALN and the like: known, ignored.
                _ => self.p.state = State::Ground,
            },
            State::Csi => self.csi(b),
            State::Osc => match b {
                0x07 => self.osc_end(),
                0x1b => self.p.state = State::OscEsc,
                0x18 | 0x1a => self.p.state = State::Ground,
                0x00..=0x1f => {}
                _ => {
                    if self.p.osc.len() < MAX_OSC {
                        self.p.osc.push(b);
                    }
                }
            },
            State::OscEsc => {
                self.osc_end();
                if b != b'\\' {
                    // ESC ended the string and starts a new sequence.
                    self.p.begin(State::Esc, &[0x1b]);
                    self.byte(b);
                }
            }
            State::Str => match b {
                0x1b => self.p.state = State::StrEsc,
                0x07 | 0x18 | 0x1a => self.p.state = State::Ground,
                _ => {}
            },
            State::StrEsc => {
                if b == b'\\' {
                    self.p.state = State::Ground;
                } else {
                    self.p.begin(State::Esc, &[0x1b]);
                    self.byte(b);
                }
            }
        }
    }

    fn ground(&mut self, b: u8) {
        match b {
            0x1b => self.p.begin(State::Esc, &[0x1b]),
            0x00..=0x1f => self.control(b),
            0x7f => {}
            0x20..=0x7e => self.print(char::from(b)),
            _ => {
                let need = match b {
                    0xc2..=0xdf => 1,
                    0xe0..=0xef => 2,
                    0xf0..=0xf4 => 3,
                    _ => 0,
                };
                if need == 0 {
                    self.print(char::REPLACEMENT_CHARACTER);
                } else {
                    self.p.utf8[0] = b;
                    self.p.utf8_len = 1;
                    self.p.utf8_need = need;
                    self.p.state = State::Utf8;
                }
            }
        }
    }

    fn utf8(&mut self, b: u8) {
        if !(0x80..=0xbf).contains(&b) {
            // Truncated sequence: one replacement, then this byte afresh.
            self.p.state = State::Ground;
            self.print(char::REPLACEMENT_CHARACTER);
            self.byte(b);
            return;
        }
        let len = usize::from(self.p.utf8_len);
        self.p.utf8[len] = b;
        self.p.utf8_len += 1;
        self.p.utf8_need -= 1;
        if self.p.utf8_need > 0 {
            return;
        }
        self.p.state = State::Ground;
        let bytes = self.p.utf8;
        let c = core::str::from_utf8(&bytes[..=len])
            .ok()
            .and_then(|s| s.chars().next())
            .unwrap_or(char::REPLACEMENT_CHARACTER);
        if ('\u{80}'..='\u{9f}').contains(&c) {
            // C1 controls as UTF-8: not acted on.
            return;
        }
        self.print(c);
    }

    /// C0 controls (also executed in the middle of an escape sequence).
    fn control(&mut self, b: u8) {
        match b {
            0x07 => self.bells += 1,
            0x08 => {
                self.cur.left(1);
                self.moved();
            }
            0x09 => self.tab(),
            0x0a..=0x0c => {
                self.index();
                self.moved();
            }
            0x0d => {
                self.cur.col = 0;
                self.moved();
            }
            _ => {}
        }
    }

    fn esc(&mut self, b: u8) {
        self.p.raw(b);
        match b {
            0x18 | 0x1a => self.p.state = State::Ground,
            0x1b => self.p.begin(State::Esc, &[0x1b]),
            0x00..=0x1f => self.control(b),
            b'[' => self.p.begin(State::Csi, b"\x1b["),
            b']' => self.p.begin(State::Osc, b"\x1b]"),
            b'P' | b'X' | b'^' | b'_' => self.p.state = State::Str,
            0x20..=0x2f => self.p.state = State::EscInter,
            _ => {
                self.p.state = State::Ground;
                match b {
                    b'7' => self.save(),
                    b'8' => self.restore(),
                    b'D' => {
                        self.index();
                        self.moved();
                    }
                    b'E' => {
                        self.index();
                        self.cur.col = 0;
                        self.moved();
                    }
                    b'M' => {
                        self.reverse_index();
                        self.moved();
                    }
                    b'c' => self.reset(),
                    b'=' | b'>' | b'\\' => {}
                    _ => {
                        let raw = core::mem::take(&mut self.p.raw);
                        self.record_unknown(&raw);
                        self.p.raw = raw;
                    }
                }
            }
        }
    }

    fn csi(&mut self, b: u8) {
        if b >= 0x20 {
            self.p.raw(b);
        }
        match b {
            0x18 | 0x1a => self.p.state = State::Ground,
            0x1b => self.p.begin(State::Esc, &[0x1b]),
            0x00..=0x1f => self.control(b),
            b'0'..=b'9' if self.p.inter == 0 => self.p.digit(b),
            b';' | b':' if self.p.inter == 0 => self.p.separator(b == b':'),
            b'<'..=b'?' if !self.p.any && self.p.private == 0 && self.p.inter == 0 => {
                self.p.private = b;
            }
            0x20..=0x2f => self.p.inter = b,
            0x40..=0x7e => {
                self.p.state = State::Ground;
                self.p.finish_params();
                let handled = !self.p.invalid && self.dispatch(b);
                if !handled {
                    let raw = core::mem::take(&mut self.p.raw);
                    self.record_unknown(&raw);
                    self.p.raw = raw;
                }
            }
            _ => self.p.invalid = true,
        }
    }

    /// Act on a complete CSI; `false` if not recognized.
    fn dispatch(&mut self, fin: u8) -> bool {
        let (private, inter) = (self.p.private, self.p.inter);
        match (private, inter, fin) {
            (0, 0, b'A') => self.up(self.p.count(0)),
            (0, 0, b'B') => self.down(self.p.count(0)),
            (0, 0, b'C') => {
                self.cur.right(self.p.count(0), self.bounds());
                self.moved();
            }
            (0, 0, b'D') => {
                self.cur.left(self.p.count(0));
                self.moved();
            }
            (0, 0, b'E') => {
                self.down(self.p.count(0));
                self.cur.col = 0;
            }
            (0, 0, b'F') => {
                self.up(self.p.count(0));
                self.cur.col = 0;
            }
            (0, 0, b'G' | b'`') => self.goto(self.cur.row, self.p.count(0) - 1),
            (0, 0, b'H' | b'f') => self.goto(self.p.count(0) - 1, self.p.count(1) - 1),
            (0, 0, b'd') => self.goto(self.p.count(0) - 1, self.cur.col),
            (0, 0, b'K') => self.erase_line(self.p.get(0)),
            (0, 0, b'J') => self.erase_display(self.p.get(0)),
            (0, 0, b'X') => {
                let (row, col) = (self.cur.row, self.cur.col);
                self.erase(row, col, col.saturating_add(self.p.count(0)));
                self.cur.pending = false;
            }
            (0, 0, b'S') => self.scroll_up(self.p.count(0)),
            (0, 0, b'T') => self.scroll_down(self.p.count(0)),
            (0, 0, b'm') => self.sgr(),
            (0, 0, b's') if self.p.n == 0 => self.save(),
            (0, 0, b'u') if self.p.n == 0 => self.restore(),
            (0, 0, b'n') => match self.p.get(0) {
                5 => self.replies.extend_from_slice(b"\x1b[0n"),
                6 => {
                    let (row, col) = (self.cur.row + 1, self.cur.col + 1);
                    self.reply(b"\x1b[", &[row, col], b"R");
                }
                _ => return false,
            },
            (0, 0, b'c') if self.p.get(0) == 0 => self.replies.extend_from_slice(b"\x1b[?62;22c"),
            (b'>', 0, b'c') => self.replies.extend_from_slice(b"\x1b[>1;10;0c"),
            (b'?', 0, b'h' | b'l') => {
                for i in 0..self.p.n {
                    self.dec_mode(self.p.get(i), fin == b'h');
                }
            }
            (b'?', b'$', b'p') => {
                let mode = self.p.get(0);
                let v = match self.dec_mode_value(mode) {
                    Some(true) => 1,
                    Some(false) => 2,
                    None => 0,
                };
                self.reply(b"\x1b[?", &[usize::from(mode), v], b"$y");
            }
            (b'?', 0, b'u') => {
                let flags = self.modes.kitty_flags() as usize;
                self.reply(b"\x1b[?", &[flags], b"u");
            }
            (b'>', 0, b'u') => {
                if self.modes.kitty.len() >= KITTY_STACK {
                    self.modes.kitty.remove(0);
                }
                self.modes.kitty.push(u32::from(self.p.get(0)));
            }
            (b'<', 0, b'u') => {
                let n = self.p.count(0).min(self.modes.kitty.len());
                let keep = self.modes.kitty.len() - n;
                self.modes.kitty.truncate(keep);
            }
            (b'=', 0, b'u') => {
                let flags = u32::from(self.p.get(0));
                let cur = self.modes.kitty_flags();
                let new = match self.p.get(1) {
                    0 | 1 => flags,
                    2 => cur | flags,
                    3 => cur & !flags,
                    _ => return false,
                };
                match self.modes.kitty.last_mut() {
                    Some(top) => *top = new,
                    None => self.modes.kitty.push(new),
                }
            }
            // XTMODKEYS (`CSI > 4 ; 2 m`) and DECSCUSR (`CSI n SP q`): known, ignored.
            (b'>', 0, b'm') | (0, b' ', b'q') => {}
            _ => return false,
        }
        true
    }

    /// Queue `head n1;n2… tail`.
    fn reply(&mut self, head: &[u8], nums: &[usize], tail: &[u8]) {
        self.replies.extend_from_slice(head);
        for (i, &n) in nums.iter().enumerate() {
            if i > 0 {
                self.replies.push(b';');
            }
            let mut buf = [0u8; 20];
            let mut k = buf.len();
            let mut n = n;
            loop {
                k -= 1;
                buf[k] = b'0' + (n % 10) as u8;
                n /= 10;
                if n == 0 {
                    break;
                }
            }
            self.replies.extend_from_slice(&buf[k..]);
        }
        self.replies.extend_from_slice(tail);
    }

    fn dec_mode(&mut self, mode: u16, on: bool) {
        let m = &mut self.modes;
        match mode {
            7 => {
                m.autowrap = on;
                if !on {
                    self.cur.pending = false;
                }
            }
            25 => m.cursor_visible = on,
            1004 => m.focus = on,
            2004 => m.bracketed_paste = on,
            2026 => m.sync = on,
            _ => {
                if let Some(i) = m.other.iter().position(|&(k, _)| k == mode) {
                    m.other[i].1 = on;
                } else if m.other.len() < crate::OTHER_MODES {
                    m.other.push((mode, on));
                }
            }
        }
    }

    fn dec_mode_value(&self, mode: u16) -> Option<bool> {
        let m = &self.modes;
        match mode {
            7 => Some(m.autowrap),
            25 => Some(m.cursor_visible),
            1004 => Some(m.focus),
            2004 => Some(m.bracketed_paste),
            2026 => Some(m.sync),
            _ => m.other_mode(mode),
        }
    }

    fn sgr(&mut self) {
        let p = &self.p;
        if p.n == 0 {
            self.pen = Style::default();
            return;
        }
        let mut pen = self.pen;
        let mut i = 0;
        // Sub-parameters following parameter `i` (colon form).
        let subs = |i: usize| (i + 1..p.n).take_while(|&k| p.sub[k]).count();
        while i < p.n {
            let v = p.get(i);
            let ns = subs(i);
            match v {
                0 => pen = Style::default(),
                1 => pen.bold = true,
                2 => pen.dim = true,
                3 => pen.italic = true,
                4 => pen.underline = ns == 0 || p.get(i + 1) != 0,
                7 => pen.inverse = true,
                21 => pen.underline = true,
                22 => {
                    pen.bold = false;
                    pen.dim = false;
                }
                23 => pen.italic = false,
                24 => pen.underline = false,
                27 => pen.inverse = false,
                30..=37 => pen.fg = Some(Color::Ansi((v - 30) as u8)),
                39 => pen.fg = None,
                40..=47 => pen.bg = Some(Color::Ansi((v - 40) as u8)),
                49 => pen.bg = None,
                90..=97 => pen.fg = Some(Color::Ansi((v - 90 + 8) as u8)),
                100..=107 => pen.bg = Some(Color::Ansi((v - 100 + 8) as u8)),
                38 | 48 => {
                    let (color, used) = if ns > 0 {
                        ext_color_sub(p, i, ns)
                    } else {
                        ext_color(p, i)
                    };
                    if let Some(c) = color {
                        if v == 38 {
                            pen.fg = Some(c);
                        } else {
                            pen.bg = Some(c);
                        }
                    }
                    i += used;
                }
                _ => {}
            }
            if v != 38 && v != 48 {
                i += ns;
            }
            i += 1;
        }
        self.pen = pen;
    }

    fn osc_end(&mut self) {
        self.p.state = State::Ground;
        let osc = core::mem::take(&mut self.p.osc);
        if let Some(rest) = osc.strip_prefix(b"133;") {
            let text = String::from_utf8_lossy(rest);
            let mut chars = text.chars();
            let kind = chars.next().unwrap_or(' ');
            let params = chars
                .as_str()
                .strip_prefix(';')
                .unwrap_or(chars.as_str())
                .to_owned();
            let row = self.cursor_abs_row();
            self.marks.push(Mark {
                kind,
                params,
                row,
                col: self.cur.col,
            });
        }
        self.p.osc = osc;
        self.p.osc.clear();
    }
}

fn byte(v: u16) -> u8 {
    u8::try_from(v).unwrap_or(u8::MAX)
}

/// `38;5;n` / `38;2;r;g;b` (semicolon form): the color and how many extra
/// parameters it used.
fn ext_color(p: &Parser, i: usize) -> (Option<Color>, usize) {
    match p.get(i + 1) {
        5 if i + 2 < p.n => (Some(Color::Indexed(byte(p.get(i + 2)))), 2),
        2 if i + 4 < p.n => (
            Some(Color::Rgb(
                byte(p.get(i + 2)),
                byte(p.get(i + 3)),
                byte(p.get(i + 4)),
            )),
            4,
        ),
        _ => (None, (p.n - i - 1).min(1)),
    }
}

/// `38:5:n` / `38:2:[cs]:r:g:b` (colon form, `ns` sub-parameters).
fn ext_color_sub(p: &Parser, i: usize, ns: usize) -> (Option<Color>, usize) {
    let color = match (p.get(i + 1), ns) {
        (5, 2..) => Some(Color::Indexed(byte(p.get(i + 2)))),
        (2, 4) => Some(Color::Rgb(
            byte(p.get(i + 2)),
            byte(p.get(i + 3)),
            byte(p.get(i + 4)),
        )),
        (2, 5..) => Some(Color::Rgb(
            byte(p.get(i + 3)),
            byte(p.get(i + 4)),
            byte(p.get(i + 5)),
        )),
        _ => None,
    };
    (color, ns)
}
