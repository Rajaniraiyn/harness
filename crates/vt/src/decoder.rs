//! The non-blocking decoder: bytes in, [`Input`]s out, deadlines reported.

use alloc::vec::Vec;
use core::time::Duration;

use crate::decode::{self, Item, MAX_PASTE, PASTE_END, Source, Stalled};
use crate::keys::{Input, KeyCode, KeyEvent};
use crate::win32::{KeyRecord, Records};

/// One step of [`Decoder::next`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Step {
    /// A decoded input item.
    Input(Input),
    /// Nothing more until new bytes arrive or `deadline` passes (then call
    /// [`Decoder::expire`]). `None`: wait for bytes only (nothing buffered,
    /// or a paste waiting for its end marker).
    NeedMore {
        /// When the unfinished item stops waiting, if it does.
        deadline: Option<Duration>,
    },
}

/// Terminal bytes → [`Input`]s without ever waiting.
///
/// An item whose bytes are all here decodes now. An unfinished one (a lone
/// `Esc`, a split sequence or UTF-8 character) stalls with the deadline a
/// blocking read would have waited until (30 ms after `ESC`, 100 ms inside
/// a sequence); the caller waits — asynchronously — for more bytes or that
/// deadline and then calls [`expire`](Self::expire), which places the gap
/// where the bytes stopped. Re-decoding the stalled item from its first byte
/// gives exactly what a blocking read with timeouts would have.
///
/// A bracketed paste waits for its end marker with no deadline; only new
/// bytes are scanned for it, and past the paste budget (1 MiB by default)
/// the middle of the body is dropped as it arrives, so memory stays bounded.
///
/// Records in win32-input-mode (`CSI Vk;Sc;Uc;Kd;Cs;Rc _`) become keys via
/// [`win32::Records`](crate::win32::Records); records without a virtual key
/// (text the console host synthesized, e.g. a remote terminal's bytes) are
/// themselves VT and are decoded by a nested decoder whose output keeps its
/// place before later physical keys. Once that is in a paste, all records are
/// text of it.
///
/// `now` passed to [`next`](Self::next) only dates new deadlines: a deadline
/// takes effect when the caller calls [`expire`](Self::expire), so bytes that
/// were already waiting in the OS when the caller woke up late still finish
/// their sequence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decoder {
    /// The terminal's bytes.
    main: Core,
    /// Text the console host synthesized (records with no virtual key).
    synth: Option<Core>,
    records: Records,
    /// A record's key still to be repeated `n` more times.
    held: Option<(KeyEvent, u16)>,
    /// Records are dropped (a decoder modelling the synthesized-text one).
    #[cfg(any(test, kani))]
    nested: bool,
}

/// The byte machine: buffer, stall, expired gap, paste. No records, no
/// nesting (so nothing here is recursive).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Core {
    buf: Vec<u8>,
    /// Start of the next undecoded item.
    pos: usize,
    /// The last decode ran out of bytes.
    stall: Option<Stall>,
    /// An expired wait: reads of byte `gap` time out (the bytes stopped there).
    gap: Option<usize>,
    /// A bracketed paste body starts at `pos`; so much of it was scanned for
    /// the end marker.
    paste: Option<usize>,
    max_paste: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stall {
    /// `buf.len()` when the decode stalled (no new bytes: still stalled).
    len: usize,
    deadline: Duration,
}

/// Replays buffered bytes: past the end the decode stalls (noting the wait
/// it wanted); at an expired gap the read times out.
struct Replay<'a> {
    bytes: &'a [u8],
    used: usize,
    gap: Option<usize>,
    wanted: Duration,
}

impl Source for Replay<'_> {
    fn next(&mut self, timeout: Duration) -> Result<Option<u8>, Stalled> {
        if self.gap == Some(self.used) {
            return Ok(None);
        }
        if let Some(&b) = self.bytes.get(self.used) {
            self.used += 1;
            return Ok(Some(b));
        }
        self.wanted = timeout;
        Err(Stalled)
    }

    fn unread(&mut self) {
        self.used = self.used.saturating_sub(1);
    }
}

/// Buffer bytes kept once they are consumed.
const KEEP: usize = 64 << 10;

impl Core {
    const fn new(max_paste: usize) -> Self {
        Core {
            buf: Vec::new(),
            pos: 0,
            stall: None,
            gap: None,
            paste: None,
            max_paste,
        }
    }

    /// Drop consumed bytes once they are at least half the buffer.
    fn compact(&mut self) {
        if self.pos > 0 && self.pos * 2 >= self.buf.len() {
            let n = self.pos;
            self.buf.drain(..n);
            // (A paste may have been huge.)
            self.buf.shrink_to(KEEP);
            if let Some(s) = &mut self.stall {
                s.len -= n;
            }
            if let Some(g) = &mut self.gap {
                *g -= n;
            }
            self.pos = 0;
        }
    }

    fn extend(&mut self, bytes: &[u8]) {
        self.compact();
        self.buf.extend_from_slice(bytes);
    }

    fn ready(&self) -> bool {
        let len = self.buf.len();
        match self.paste {
            Some(scanned) => len - self.pos > scanned,
            None => self.pos < len && self.stall.is_none_or(|s| s.len != len),
        }
    }

    fn deadline(&self) -> Option<Duration> {
        self.stall.map(|s| s.deadline)
    }

    fn expire(&mut self, now: Duration) {
        if let Some(s) = self.stall
            && s.deadline <= now
        {
            self.stall = None;
            self.gap = Some(s.len);
        }
    }

    fn time_out(&mut self) {
        if let Some(s) = self.stall.take() {
            self.gap = Some(s.len);
        }
    }

    /// Decode the item at `pos`, and how long it is, without consuming it.
    /// `None`: out of bytes, or stalled.
    fn step(&mut self, now: Duration) -> Option<(Item, usize)> {
        if !self.ready() {
            return None;
        }
        if let Some(scanned) = self.paste {
            return self.scan_paste(scanned);
        }
        let first = self.buf[self.pos];
        // ASCII fast path: one byte, one key, nothing to replay.
        if (0x20..0x7f).contains(&first) {
            let key = KeyEvent::plain(KeyCode::Char(first as char));
            return Some((Item::Input(Input::Key(key)), 1));
        }
        let mut src = Replay {
            bytes: &self.buf[self.pos + 1..],
            used: 0,
            gap: self.gap.map(|g| g - self.pos - 1),
            wanted: Duration::ZERO,
        };
        let Ok(item) = decode::decode(first, &mut src) else {
            self.stall = Some(Stall {
                len: self.buf.len(),
                deadline: now.saturating_add(src.wanted),
            });
            return None;
        };
        Some((item, 1 + src.used))
    }

    /// Consume the `used` bytes of the item [`step`](Self::step) returned.
    fn consume(&mut self, used: usize, item: &Item) {
        self.pos += used;
        self.stall = None;
        if self.gap.is_some_and(|g| g <= self.pos) {
            self.gap = None;
        }
        self.paste = (*item == Item::PasteStart).then_some(0);
    }

    /// In a paste: look for the end marker in the new bytes only (it may
    /// straddle reads, so the last 5 scanned bytes are looked at again).
    /// Over budget, the body's middle is cut in place, keeping its first
    /// `max_paste` bytes and the last 5 (a marker's possible start).
    fn scan_paste(&mut self, scanned: usize) -> Option<(Item, usize)> {
        let tail = PASTE_END.len() - 1;
        let body = &self.buf[self.pos..];
        let from = scanned.saturating_sub(tail);
        if let Some(i) = decode::paste_end(&body[from..]) {
            let end = from + i;
            let text = decode::normalize_newlines(&body[..end.min(self.max_paste)]);
            return Some((Item::Input(Input::Paste(text)), end + PASTE_END.len()));
        }
        let len = body.len();
        let keep = self.pos + self.max_paste;
        if len > self.max_paste + tail {
            let end = self.pos + len - tail;
            self.buf.copy_within(end.., keep);
            self.buf.truncate(keep + tail);
        }
        self.paste = Some(self.buf.len() - self.pos);
        None
    }

    fn check(&self) {
        let len = self.buf.len();
        assert!(self.pos <= len, "pos {} > len {len}", self.pos);
        if let Some(s) = self.stall {
            assert!(
                self.pos < s.len && s.len <= len,
                "stall at {} outside ({}, {len}]",
                s.len,
                self.pos
            );
        }
        if let Some(g) = self.gap {
            assert!(
                self.pos < g && g <= len,
                "gap at {g} outside ({}, {len}]",
                self.pos
            );
            assert!(self.stall.is_none(), "an expired wait is not also stalled");
        }
        if let Some(scanned) = self.paste {
            assert!(
                self.stall.is_none() && self.gap.is_none(),
                "a paste waits untimed"
            );
            assert!(scanned <= len - self.pos, "scanned past the body");
            assert!(
                scanned < self.max_paste + PASTE_END.len(),
                "paste over budget: {scanned}"
            );
        }
    }
}

impl Default for Decoder {
    fn default() -> Self {
        Decoder::new()
    }
}

impl Decoder {
    /// An empty decoder with the default paste budget ([`MAX_PASTE`]).
    pub const fn new() -> Self {
        Decoder::with_max_paste(MAX_PASTE)
    }

    /// An empty decoder keeping at most `max` bytes of each paste.
    pub const fn with_max_paste(max: usize) -> Self {
        Decoder {
            main: Core::new(max),
            synth: None,
            records: Records::new(),
            held: None,
            #[cfg(any(test, kani))]
            nested: false,
        }
    }

    /// Append bytes that arrived.
    pub fn extend(&mut self, bytes: &[u8]) {
        self.main.extend(bytes);
    }

    /// [`next`](Self::next) can make progress without new input or expiry.
    #[cfg(any(test, kani))]
    pub(crate) fn ready(&self) -> bool {
        self.held.is_some() || self.main.ready() || self.synth.as_ref().is_some_and(Core::ready)
    }

    /// When the earliest unfinished item stops waiting, if any does.
    pub(crate) fn deadline(&self) -> Option<Duration> {
        let synth = self.synth.as_ref().and_then(Core::deadline);
        match (self.main.deadline(), synth) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// A wait whose deadline is at or before `now` ends: the stalled item
    /// times out where its bytes stopped. Waits with later deadlines (an
    /// earlier deadline elsewhere does not cut them short) are untouched.
    pub fn expire(&mut self, now: Duration) {
        self.main.expire(now);
        if let Some(s) = &mut self.synth {
            s.expire(now);
        }
    }

    /// No more bytes will come: every timed wait ends now, whatever its
    /// deadline (end of input; a Windows console whose VT input was turned
    /// off). A paste still waits for its end marker.
    pub fn time_out(&mut self) {
        self.main.time_out();
        if let Some(s) = &mut self.synth {
            s.time_out();
        }
    }

    /// Decode the next input from the bytes that are here.
    pub fn next(&mut self, now: Duration) -> Step {
        loop {
            if let Some((key, n)) = self.held {
                self.held = (n > 1).then_some((key, n - 1));
                return Step::Input(Input::Key(key));
            }
            let Some((item, used)) = self.main.step(now) else {
                return match self.synth_input(now) {
                    Some(input) => Step::Input(input),
                    None => Step::NeedMore {
                        deadline: self.deadline(),
                    },
                };
            };
            // Synthesized text typed before this item goes first.
            let synthesized = matches!(&item, Item::Record(r) if r.virtual_key == 0);
            if !synthesized && let Some(input) = self.synth_input(now) {
                return Step::Input(input);
            }
            self.main.consume(used, &item);
            match item {
                Item::Input(input) => return Step::Input(input),
                Item::Record(rec) => self.record(&rec),
                Item::Nothing | Item::PasteStart => {}
            }
        }
    }

    /// The next input of the synthesized-text decoder, if it has one now.
    /// Records inside synthesized text are dropped.
    fn synth_input(&mut self, now: Duration) -> Option<Input> {
        let synth = self.synth.as_mut()?;
        loop {
            let (item, used) = synth.step(now)?;
            synth.consume(used, &item);
            if let Item::Input(input) = item {
                return Some(input);
            }
        }
    }

    fn record(&mut self, rec: &KeyRecord) {
        #[cfg(any(test, kani))]
        if self.nested {
            return;
        }
        let pasting = self.synth.as_ref().is_some_and(|s| s.paste.is_some());
        if rec.virtual_key == 0 || pasting {
            // No key behind it: text the host synthesized, itself VT. Or it is
            // between paste marks, where a host makes keys of what a keyboard
            // could have typed: an Enter there submits nothing.
            if let Some((c, n)) = self.records.text(rec) {
                let max = self.main.max_paste;
                let synth = self.synth.get_or_insert_with(|| Core::new(max));
                let mut utf8 = [0; 4];
                let bytes = c.encode_utf8(&mut utf8).as_bytes();
                for _ in 0..n {
                    synth.extend(bytes);
                }
            }
        } else if let Some((key, n)) = self.records.key(rec) {
            self.held = Some((key, n));
        }
    }

    /// Asserts every structural invariant (called by tests and the simulator).
    ///
    /// # Panics
    /// If an invariant does not hold.
    pub fn check(&self) {
        self.main.check();
        if let Some((_, n)) = self.held {
            assert!(n >= 1, "held key with no repeats");
        }
        self.records.check();
        if let Some(s) = &self.synth {
            #[cfg(any(test, kani))]
            assert!(
                !self.nested,
                "a records-dropping decoder has no synthesized text"
            );
            s.check();
        }
    }

    /// Nothing carried between items except buffered bytes (no repeats, no
    /// pending surrogate, no synthesized text).
    #[cfg(any(test, kani))]
    pub(crate) fn quiescent(&self) -> bool {
        self.held.is_none() && self.records == Records::new() && self.synth.is_none()
    }

    /// The undecoded bytes.
    #[cfg(any(test, kani))]
    pub(crate) fn rest(&self) -> &[u8] {
        &self.main.buf[self.main.pos..]
    }

    /// A paste is waiting for its end marker.
    #[cfg(any(test, kani))]
    pub(crate) fn in_paste(&self) -> bool {
        self.main.paste.is_some()
    }

    /// A decoder like the one for synthesized text (records dropped).
    #[cfg(any(test, kani))]
    pub(crate) fn nested_for_tests() -> Self {
        let mut d = Decoder::new();
        d.nested = true;
        d
    }

    /// Bytes still kept (memory bound checks).
    #[cfg(any(test, kani))]
    pub(crate) fn kept(&self) -> usize {
        self.main.buf.len()
    }
}
