//! Properties of the decoder and the console-record translation (input-and-repl.md
//! §8, invariants 1–8). Each `prop_*` is the single source of truth; the
//! harnesses below only choose inputs. See docs/VERIFICATION.md.

use core::time::Duration;

use crate::decode::{self, Item, PASTE_END, Source, Stalled};
use crate::win32::{self, KeyRecord, Records};
use crate::{Decoder, Input, KeyCode, KeyEvent, Mods, Step};

/// Decode until `NeedMore`, checking invariants after every step. Returns
/// the deadline `NeedMore` reported. `budget` bounds the number of inputs
/// (no step may loop without consuming).
pub(crate) fn drain(
    d: &mut Decoder,
    now: Duration,
    out: &mut Vec<Input>,
    budget: usize,
    idempotent: bool,
) -> Option<Duration> {
    loop {
        d.check();
        match d.next(now) {
            Step::Input(i) => {
                out.push(i);
                assert!(
                    out.len() <= budget,
                    "more than {budget} inputs: no progress or too many keys"
                );
            }
            Step::NeedMore { deadline } => {
                d.check();
                assert!(!d.ready(), "NeedMore while ready: a busy loop");
                assert_eq!(d.deadline(), deadline, "reported deadline is the decoder's");
                if idempotent {
                    let before = d.clone();
                    assert_eq!(
                        d.next(now),
                        Step::NeedMore { deadline },
                        "NeedMore is idempotent"
                    );
                    assert_eq!(*d, before, "NeedMore with no new bytes changes nothing");
                }
                return deadline;
            }
        }
    }
}

/// Most inputs `bytes` can give: one per byte, except a record's repeat
/// count (≤ 64 keys from ≥ 13 bytes).
pub(crate) fn budget(bytes: usize) -> usize {
    bytes * 5 + 1
}

/// Feed `bursts` one by one; at each gap (if `gaps`) and at the end, every
/// wait times out at its deadline.
pub(crate) fn run(bursts: &[&[u8]], gaps: bool, max_paste: usize, idempotent: bool) -> Vec<Input> {
    let total: usize = bursts.iter().map(|b| b.len()).sum();
    let mut d = Decoder::with_max_paste(max_paste);
    let mut out = Vec::new();
    let mut now = Duration::ZERO;
    let mut deadline = None;
    for (i, b) in bursts.iter().enumerate() {
        d.extend(b);
        deadline = drain(&mut d, now, &mut out, budget(total), idempotent);
        if gaps || i + 1 == bursts.len() {
            while let Some(t) = deadline {
                now = now.max(t);
                d.expire(now);
                deadline = drain(&mut d, now, &mut out, budget(total), idempotent);
            }
        }
    }
    while let Some(t) = deadline {
        now = now.max(t);
        d.expire(now);
        deadline = drain(&mut d, now, &mut out, budget(total), idempotent);
    }
    out
}

/// All of `bytes` at once, then every wait times out.
pub(crate) fn all(bytes: &[u8]) -> Vec<Input> {
    run(&[bytes], true, decode::MAX_PASTE, false)
}

/// Bytes in bursts, read blocking: inside a burst bytes are immediate; at a
/// boundary a timed read times out (and consumes the gap); an untimed read
/// continues with the next burst.
struct Bursts<'a> {
    chunks: &'a [&'a [u8]],
    i: usize,
    j: usize,
}

impl Bursts<'_> {
    fn untimed(&mut self) -> Option<u8> {
        loop {
            let b = self.chunks.get(self.i)?;
            if let Some(&x) = b.get(self.j) {
                self.j += 1;
                return Some(x);
            }
            self.i += 1;
            self.j = 0;
        }
    }
}

impl Source for Bursts<'_> {
    fn next(&mut self, _: Duration) -> Result<Option<u8>, Stalled> {
        let Some(b) = self.chunks.get(self.i) else {
            return Ok(None);
        };
        if let Some(&x) = b.get(self.j) {
            self.j += 1;
            return Ok(Some(x));
        }
        self.i += 1;
        self.j = 0;
        Ok(None)
    }

    fn unread(&mut self) {
        self.j -= 1;
    }
}

/// The blocking reference: the same item decoder over [`Bursts`], pastes
/// read untimed. `None` when the input holds synthesized-text records
/// (their nested decoder has its own timing; see `prop_synth_text`).
fn blocking(bursts: &[&[u8]], max_paste: usize) -> Option<Vec<Input>> {
    let mut src = Bursts {
        chunks: bursts,
        i: 0,
        j: 0,
    };
    let mut records = Records::new();
    let mut out = Vec::new();
    while let Some(first) = src.untimed() {
        match decode::decode(first, &mut src).expect("blocking reads never stall") {
            Item::Input(i) => out.push(i),
            Item::Nothing => {}
            Item::Record(r) if r.virtual_key == 0 => return None,
            Item::Record(r) => records.push(&r, &mut out),
            Item::PasteStart => {
                let (mut kept, mut total, mut last) = (Vec::new(), 0usize, Vec::new());
                loop {
                    let Some(b) = src.untimed() else {
                        return Some(out); // never ended: the paste is still waiting
                    };
                    total += 1;
                    if kept.len() < max_paste {
                        kept.push(b);
                    }
                    last.push(b);
                    if last.len() > PASTE_END.len() {
                        last.remove(0);
                    }
                    if last == PASTE_END {
                        kept.truncate((total - PASTE_END.len()).min(max_paste));
                        out.push(Input::Paste(decode::normalize_newlines(&kept)));
                        break;
                    }
                }
            }
        }
    }
    Some(out)
}

/// Split `bytes` at `cuts` (taken modulo the length), dropping empty bursts
/// (two gaps with nothing between are one gap).
fn split<'a>(bytes: &'a [u8], cuts: &[u8]) -> Vec<&'a [u8]> {
    let mut at: Vec<usize> = cuts
        .iter()
        .map(|&c| usize::from(c) % (bytes.len() + 1))
        .collect();
    at.sort_unstable();
    let mut out = Vec::new();
    let mut from = 0;
    for c in at.into_iter().chain([bytes.len()]) {
        if c > from {
            out.push(&bytes[from..c]);
            from = c;
        }
    }
    out
}

/// A paste budget from a fuzzed byte: small budgets exercise the cut.
pub(crate) fn budget_from(b: u8) -> usize {
    if b < 128 {
        usize::from(b % 16)
    } else {
        decode::MAX_PASTE
    }
}

/// Invariants 1, 2, 4: any bytes in any bursts, expired at every gap, decode
/// to what a blocking read of the same bursts gives; no panic, progress, ≤
/// the input budget, `NeedMore` idempotent and not ready. (A paste left
/// open is closed at the end, both ways.)
pub(crate) fn prop_split_matches_blocking(bytes: &[u8], cuts: &[u8], max_paste: usize) {
    let mut bursts = split(bytes, cuts);
    bursts.push(PASTE_END);
    let got = run(&bursts, true, max_paste, true);
    if let Some(want) = blocking(&bursts, max_paste) {
        assert_eq!(got, want, "bursts {bursts:?}");
    }
}

/// Chunking invariance: bytes arriving in any chunks with no time passing
/// between them decode exactly as all at once.
pub(crate) fn prop_chunk_invariant(bytes: &[u8], cuts: &[u8], max_paste: usize) {
    let mut bursts = split(bytes, cuts);
    bursts.push(PASTE_END);
    let whole: Vec<u8> = bursts.concat();
    let got = run(&bursts, false, max_paste, false);
    let want = run(&[&whole], true, max_paste, false);
    assert_eq!(got, want, "chunks {bursts:?}");
}

/// Invariant 3: once an input is returned, its bytes are never needed: the
/// bytes still buffered decode, on their own, to the rest of the inputs.
pub(crate) fn prop_no_lookahead(bytes: &[u8]) {
    let mut d = Decoder::new();
    d.extend(bytes);
    let mut out = Vec::new();
    let mut now = Duration::ZERO;
    // (index into out, decoder state just after that input)
    let mut marks = Vec::new();
    loop {
        match d.next(now) {
            Step::Input(i) => {
                out.push(i);
                if d.quiescent() {
                    marks.push((out.len(), d.rest().to_vec()));
                }
                assert!(out.len() <= budget(bytes.len()), "no progress");
            }
            Step::NeedMore { deadline: Some(t) } => {
                now = now.max(t);
                d.expire(now);
            }
            Step::NeedMore { deadline: None } => break,
        }
    }
    for (n, rest) in marks {
        assert_eq!(all(&rest), out[n..], "after input {n}: rest {rest:?}");
    }
}

/// Invariant 5: a bracketed paste keeps the first `max_paste` body bytes,
/// newline-normalized, valid UTF-8 without `\r`, while memory stays within
/// the budget plus one read; whatever follows its end marker is intact.
pub(crate) fn prop_paste(body: &[u8], tail: &[u8], cuts: &[u8], max_paste: usize) {
    let mut input = b"\x1b[200~".to_vec();
    input.extend_from_slice(body);
    input.extend_from_slice(PASTE_END);
    input.extend_from_slice(tail);
    let stream = &input[6..];
    let end = decode::paste_end(stream).expect("a marker was appended");
    let text = decode::normalize_newlines(&stream[..end.min(max_paste)]);
    assert!(!text.contains('\r'), "no CR in a paste");
    // The start marker is its own read (a gap inside it is no paste).
    let mut bursts = vec![&input[..6]];
    bursts.extend(split(&input[6..], cuts));
    let biggest = bursts.iter().map(|b| b.len()).max().unwrap_or(0);
    let mut d = Decoder::with_max_paste(max_paste);
    let mut out = Vec::new();
    let mut now = Duration::ZERO;
    for b in &bursts {
        d.extend(b);
        let mut deadline = drain(&mut d, now, &mut out, budget(input.len()), false);
        if out.is_empty() {
            let bound = 6 + max_paste + PASTE_END.len() - 1 + biggest;
            assert!(d.kept() <= bound, "paste memory {} > {bound}", d.kept());
        }
        while let Some(t) = deadline {
            now = now.max(t);
            d.expire(now);
            deadline = drain(&mut d, now, &mut out, budget(input.len()), false);
        }
    }
    // What follows the marker, in the same bursts (expired at the same gaps).
    let start = input.len() - (stream.len() - end - PASTE_END.len());
    let mut after = Vec::new();
    let mut at = 0;
    for b in &bursts {
        let e = at + b.len();
        if e > start {
            after.push(&input[at.max(start)..e]);
        }
        at = e;
    }
    let mut want = vec![Input::Paste(text)];
    want.extend(run(&after, true, max_paste, false));
    assert_eq!(out, want, "paste in {bursts:?}");
}

/// Invariant 6: `expire(t)` before the deadline changes nothing.
pub(crate) fn prop_expire_early(bytes: &[u8], early: u64) {
    let mut d = Decoder::new();
    d.extend(bytes);
    let mut out = Vec::new();
    let now = Duration::from_millis(5);
    if let Some(deadline) = drain(&mut d, now, &mut out, budget(bytes.len()), false) {
        let t = Duration::from_nanos(early % deadline.as_nanos().max(1) as u64);
        assert!(t < deadline);
        let before = d.clone();
        d.expire(t);
        assert_eq!(
            d, before,
            "expire({t:?}) before {deadline:?} changed the decoder"
        );
    }
}

/// Invariant 7: modifier parameters map into {Shift, Alt, Ctrl, Super};
/// 0 and 1 are none; the first four bits are exact.
pub(crate) fn prop_mods_from_param(n: u32) {
    let m = Mods::from_param(n);
    assert!(Mods::ALL.contains(m), "{n} → {m:?}");
    assert_eq!(Mods::from_param(0), Mods::NONE);
    assert_eq!(Mods::from_param(1), Mods::NONE);
    let bits = n.saturating_sub(1);
    assert_eq!(
        m.0 & 0b111,
        (bits & 0b111) as u8,
        "Shift/Alt/Ctrl bits of {n}"
    );
    assert_eq!(
        m.contains(Mods::SUPER),
        bits & 0b11_1000 != 0,
        "Super/Hyper/Meta of {n}"
    );
}

/// A text key's character, or the input itself.
#[derive(Debug, PartialEq, Eq)]
enum Canon {
    Text(char),
    Other(Input),
}

fn canon(inputs: &[Input]) -> Vec<Canon> {
    let mut out = Vec::new();
    for i in inputs {
        if let Some(c) = win32::paste_char(i) {
            out.push(Canon::Text(c));
        } else {
            out.push(Canon::Other(i.clone()));
        }
    }
    out
}

/// Invariant 8a: coalescing keeps every text character and every other
/// input in order; with fewer than two text keys nothing changes; every
/// paste it makes has ≥ 2 characters; a trailing plain Enter stays last.
pub(crate) fn prop_coalesce(before: &[Input]) {
    assert!(
        !before.iter().any(|i| matches!(i, Input::Paste(_))),
        "batches are keys"
    );
    let mut after = before.to_vec();
    win32::coalesce_paste(&mut after);
    let text_keys = before
        .iter()
        .filter(|i| win32::paste_char(i).is_some())
        .count();
    if text_keys < 2 {
        assert_eq!(after, before, "fewer than two text keys: untouched");
        return;
    }
    let mut expanded = Vec::new();
    for i in &after {
        if let Input::Paste(s) = i {
            assert!(s.chars().nth(1).is_some(), "a paste of one key: {s:?}");
            expanded.extend(s.chars().map(Canon::Text));
        } else {
            expanded.extend(canon(core::slice::from_ref(i)));
        }
    }
    assert_eq!(expanded, canon(before), "order of {before:?} → {after:?}");
    if before.last().is_some_and(win32::is_plain_enter) {
        assert!(
            after.last().is_some_and(win32::is_plain_enter),
            "trailing Enter stays last"
        );
    }
}

/// Invariant 8b: surrogate joining gives exactly the valid characters of
/// the units (lone halves dropped, 0 = no character) — never a lone surrogate.
pub(crate) fn prop_surrogates(units: &[u16]) {
    let mut r = Records::new();
    let mut got = Vec::new();
    for &unit in units {
        let rec = KeyRecord {
            key_down: true,
            repeat: 1,
            virtual_key: 0x41,
            unit,
            ..KeyRecord::default()
        };
        if let Some((c, n)) = r.text(&rec) {
            assert_eq!(n, 1);
            got.push(c);
        }
        r.check();
    }
    let want: Vec<char> = char::decode_utf16(units.iter().copied().filter(|&u| u != 0))
        .filter_map(Result::ok)
        .collect();
    assert_eq!(got, want, "units {units:x?}");
}

/// Text synthesized by the console host (records with no virtual key)
/// decodes exactly as the same text arriving as bytes.
pub(crate) fn prop_synth_text(text: &str) {
    let mut records = Vec::new();
    for unit in text.encode_utf16() {
        records.extend_from_slice(format!("\x1b[0;0;{unit};1;0;1_").as_bytes());
    }
    let got = all(&records);
    let mut direct = Decoder::nested_for_tests();
    direct.extend(text.as_bytes());
    let mut want = Vec::new();
    let mut deadline = drain(
        &mut direct,
        Duration::ZERO,
        &mut want,
        budget(text.len()),
        false,
    );
    while let Some(t) = deadline {
        direct.expire(t);
        deadline = drain(&mut direct, t, &mut want, budget(text.len()), false);
    }
    if direct.in_paste() {
        return; // an open paste: both wait, nothing to compare
    }
    assert_eq!(got, want, "synthesized {text:?}");
}

/// Keys from records keep their place: a physical key after synthesized
/// text comes after that text's keys.
pub(crate) fn prop_records_keep_order(chars: &[u8]) {
    let mut bytes = Vec::new();
    let mut want = Vec::new();
    for (i, &c) in chars.iter().enumerate() {
        let c = b'a' + c % 26;
        if i % 2 == 0 {
            bytes.extend_from_slice(format!("\x1b[0;0;{c};1;0;1_").as_bytes());
        } else {
            let vk = c.to_ascii_uppercase();
            bytes.extend_from_slice(format!("\x1b[{vk};0;{c};1;0;1_").as_bytes());
        }
        want.push(Input::Key(KeyEvent::plain(KeyCode::Char(c as char))));
    }
    assert_eq!(all(&bytes), want);
}

/// Pieces that make escape-sequence structure likely in fuzzed input.
pub(crate) const PIECES: &[&[u8]] = &[
    b"a",
    b"Z",
    b"\r",
    b"\n",
    b"\t",
    b"\x7f",
    b"\x01",
    b"\x1b",
    b"\x1b[",
    b"\x1b[A",
    b"\x1b[1;5C",
    b"\x1bO",
    b"\x1bOP",
    b"\x1b[3~",
    b"\x1b[13;2u",
    b"\x1b[97:65;2:3u",
    b"\x1b[<0;1;2M",
    b"\x1b[M",
    b"\x1b[200~",
    b"\x1b[201~",
    b"\x1b[?2004;1$y",
    b"\x1b[?62;22c",
    b"\x1b[?1u",
    b"\x1b[12;40R",
    b"\x1b[I",
    b"\x1b[65;30;97;1;0;3_",
    b"\x1b[0;0;27;1;0;1_",
    b"\x1b[0;0;91;1;0;1_",
    b"\x1b[0;0;55357;1;0;1_",
    b"\x1b[0;0;56397;1;0;1_",
    b"\xc3",
    b"\xa9",
    "é".as_bytes(),
    "👍".as_bytes(),
    b"\xe1",
    b"\x1b\x1b[B",
    b";",
    b"2",
    b":",
    b"\r\n",
];

/// Concatenate the pieces chosen by `picks`.
pub(crate) fn from_pieces(picks: &[u8]) -> Vec<u8> {
    picks
        .iter()
        .flat_map(|&p| PIECES[usize::from(p) % PIECES.len()].iter().copied())
        .collect()
}

/// The fuzz entry: the first byte picks the read size and paste budget;
/// the rest is the input, fed in reads of that size, checked against the
/// blocking model and chunking invariance.
pub(crate) fn fuzz_decode(data: &[u8]) {
    let Some((&seed, bytes)) = data.split_first() else {
        return;
    };
    let size = usize::from(seed % 64) + 1;
    let cuts: Vec<u8> = (1..=bytes.len() / size)
        .map(|k| (k * size).min(255) as u8)
        .collect();
    let max = budget_from(seed);
    prop_split_matches_blocking(bytes, &cuts, max);
    prop_chunk_invariant(bytes, &cuts, max);
}

#[cfg(test)]
mod tests {
    use super::{
        PIECES, all, budget_from, from_pieces, fuzz_decode, prop_chunk_invariant, prop_coalesce,
        prop_expire_early, prop_mods_from_param, prop_no_lookahead, prop_paste,
        prop_records_keep_order, prop_split_matches_blocking, prop_surrogates, prop_synth_text,
    };
    use crate::{Input, KeyCode, KeyEvent, Mods};

    #[test]
    fn split_matches_blocking() {
        bolero::check!()
            .with_type::<(Vec<u8>, Vec<u8>, u8)>()
            .for_each(|(bytes, cuts, max)| {
                prop_split_matches_blocking(bytes, cuts, budget_from(*max));
            });
    }

    #[test]
    fn split_matches_blocking_pieces() {
        bolero::check!()
            .with_type::<(Vec<u8>, Vec<u8>, u8)>()
            .for_each(|(picks, cuts, max)| {
                prop_split_matches_blocking(&from_pieces(picks), cuts, budget_from(*max));
            });
    }

    #[test]
    fn chunk_invariant() {
        bolero::check!()
            .with_type::<(Vec<u8>, Vec<u8>, u8)>()
            .for_each(|(bytes, cuts, max)| prop_chunk_invariant(bytes, cuts, budget_from(*max)));
    }

    #[test]
    fn chunk_invariant_pieces() {
        bolero::check!()
            .with_type::<(Vec<u8>, Vec<u8>, u8)>()
            .for_each(|(picks, cuts, max)| {
                prop_chunk_invariant(&from_pieces(picks), cuts, budget_from(*max));
            });
    }

    #[test]
    fn no_lookahead() {
        bolero::check!()
            .with_type::<Vec<u8>>()
            .for_each(|picks| prop_no_lookahead(&from_pieces(&picks[..picks.len().min(24)])));
    }

    #[test]
    fn paste_bounded() {
        bolero::check!()
            .with_type::<(Vec<u8>, Vec<u8>, Vec<u8>, u8)>()
            .for_each(|(body, tail, cuts, max)| {
                prop_paste(
                    &from_pieces(body),
                    &from_pieces(tail),
                    cuts,
                    budget_from(*max),
                );
            });
    }

    #[test]
    fn expire_early_is_noop() {
        bolero::check!()
            .with_type::<(Vec<u8>, u64)>()
            .for_each(|(picks, early)| prop_expire_early(&from_pieces(picks), *early));
    }

    #[test]
    fn mods_from_param() {
        bolero::check!()
            .with_type::<u32>()
            .for_each(|n| prop_mods_from_param(*n));
        for n in [0, 1, 2, 9, 16, 17, 64, 65, 129, 255, 256, u32::MAX] {
            prop_mods_from_param(n);
        }
    }

    /// Keys a console batch is made of, chosen by byte.
    fn batch(picks: &[u8]) -> Vec<Input> {
        picks
            .iter()
            .map(|&p| {
                let code = match p % 8 {
                    0 => KeyCode::Enter,
                    1 => KeyCode::Tab,
                    2 => KeyCode::Left,
                    3 => KeyCode::Backspace,
                    _ => KeyCode::Char((b'a' + p % 26) as char),
                };
                let mods = if p >= 224 { Mods::CTRL } else { Mods::NONE };
                Input::Key(KeyEvent::new(code, mods))
            })
            .collect()
    }

    #[test]
    fn coalesce() {
        bolero::check!()
            .with_type::<Vec<u8>>()
            .for_each(|picks| prop_coalesce(&batch(picks)));
    }

    #[test]
    fn surrogates() {
        bolero::check!()
            .with_type::<Vec<u16>>()
            .for_each(|units| prop_surrogates(units));
        bolero::check!().with_type::<Vec<u8>>().for_each(|picks| {
            let units: Vec<u16> = picks
                .iter()
                .map(|&p| [0, 0x61, 0xD83D, 0xDC4D, 0xDBFF, 0xDC00, 0xE000][usize::from(p % 7)])
                .collect();
            prop_surrogates(&units);
        });
    }

    #[test]
    fn synth_text() {
        bolero::check!().with_type::<Vec<u8>>().for_each(|picks| {
            let bytes = from_pieces(&picks[..picks.len().min(16)]);
            prop_synth_text(&String::from_utf8_lossy(&bytes));
        });
    }

    #[test]
    fn records_keep_order() {
        bolero::check!()
            .with_type::<Vec<u8>>()
            .for_each(|chars| prop_records_keep_order(chars));
    }

    /// `cargo bolero test -p vt fuzz_decode --engine libfuzzer`
    #[test]
    fn fuzz_decode_harness() {
        bolero::check!().for_each(fuzz_decode);
    }

    /// Every 1- and 2-byte input, all at once and split; every 4-byte
    /// arrangement of escape-structure bytes, at every cut. Sampled under Miri.
    #[test]
    fn every_short_sequence_decodes() {
        const SEQ: [u8; 14] = [
            0x1b, b'[', b'O', b'1', b';', b'~', b'A', b'2', b'0', 0x7f, b'u', b'<', 0xc3, 0xa9,
        ];
        let step = if cfg!(miri) { 37 } else { 1 };
        for a in (0..=u8::MAX).step_by(step) {
            prop_split_matches_blocking(&[a], &[], 16);
            for b in (0..=u8::MAX).step_by(step) {
                prop_split_matches_blocking(&[a, b], &[], 16);
                prop_split_matches_blocking(&[a, b], &[1], 16);
            }
        }
        for i in (0..SEQ.len().pow(4)).step_by(step * step.min(5)) {
            let pick = |k: u32| SEQ[i / SEQ.len().pow(k) % SEQ.len()];
            let bytes = [pick(0), pick(1), pick(2), pick(3)];
            for cut in 0..=3 {
                prop_split_matches_blocking(&bytes, &[cut], 2);
            }
            prop_chunk_invariant(&bytes, &[1, 3], 2);
        }
    }

    #[test]
    fn every_pair_of_pieces() {
        let step = if cfg!(miri) { 37 } else { 1 };
        for (i, a) in PIECES.iter().enumerate() {
            for b in PIECES.iter().skip(i % step).step_by(step) {
                let bytes = [*a, *b].concat();
                prop_no_lookahead(&bytes);
                for cut in 0..=bytes.len() {
                    prop_split_matches_blocking(&bytes, &[cut as u8], 3);
                    prop_chunk_invariant(&bytes, &[cut as u8], 3);
                }
            }
        }
        assert_eq!(all(b"x").len(), 1);
    }
}

#[cfg(kani)]
mod proofs {
    use core::time::Duration;

    use super::prop_mods_from_param;
    use crate::decode::{self, Item, Source, Stalled};
    use crate::win32::{self, KeyRecord, Records};

    /// `lead`, then up to `left` bytes made up when asked for: any value,
    /// or silence, before any of them.
    struct Any {
        lead: Option<u8>,
        left: u8,
        last: Option<u8>,
        unread: bool,
    }

    impl Source for Any {
        fn next(&mut self, _: Duration) -> Result<Option<u8>, Stalled> {
            if self.unread {
                self.unread = false;
                return Ok(self.last);
            }
            if let Some(b) = self.lead.take() {
                self.last = Some(b);
                return Ok(self.last);
            }
            if self.left == 0 || kani::any() {
                return Ok(None);
            }
            self.left -= 1;
            self.last = Some(kani::any());
            Ok(self.last)
        }

        fn unread(&mut self) {
            assert!(self.last.is_some() && !self.unread, "one byte, once");
            self.unread = true;
        }
    }

    /// Invariant 1 (L4) for the item decoder, one step: any first byte and
    /// any <= 4 following bytes, with silence anywhere, decode without a
    /// panic or a stall and give <= 1 input. Decoding a whole input is a
    /// sequence of such steps, so by induction it terminates with at most
    /// one input per byte. One proof per kind of start, all of them
    /// together: a start is known while its proof runs, which keeps the
    /// other decoders out of its formula.
    fn decode_step(first: u8, lead: Option<u8>, left: u8) {
        let mut src = Any {
            lead,
            left,
            last: None,
            unread: false,
        };
        let item = decode::decode(first, &mut src);
        assert!(item.is_ok(), "reads that never stall never fail");
        core::mem::forget(item);
    }

    /// In place of a decoder this start cannot reach: proves that, and keeps
    /// it out of the formula (an `assume` alone does not).
    #[expect(dead_code, reason = "rustc does not see `stub`")]
    fn never(_: &mut impl Source) -> Result<Item, Stalled> {
        unreachable!("another start's decoder")
    }

    #[kani::proof]
    #[kani::stub(crate::decode::decode_esc, never)]
    #[kani::unwind(6)]
    fn decode_not_escape() {
        let first = kani::any();
        kani::assume(first != 0x1b);
        decode_step(first, None, 4);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn decode_csi() {
        decode_step(0x1b, Some(b'['), 3);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn decode_ss3() {
        decode_step(0x1b, Some(b'O'), 3);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn decode_escape_escape() {
        decode_step(0x1b, Some(0x1b), 3);
    }

    /// Escape and any other byte, or silence.
    #[kani::proof]
    #[kani::stub(crate::decode::decode_csi, never)]
    #[kani::stub(crate::decode::decode_ss3, never)]
    #[kani::unwind(6)]
    fn decode_escape_other() {
        let lead = kani::any();
        kani::assume(!matches!(lead, Some(b'[' | b'O' | 0x1b)));
        decode_step(0x1b, lead, if lead.is_some() { 3 } else { 0 });
    }

    /// Invariant 7 (L4): for every u32.
    #[kani::proof]
    fn mods_from_param_bounds() {
        prop_mods_from_param(kani::any());
    }

    /// Invariant 8a (L4), the plan behind coalescing, for every batch of
    /// up to 6 inputs: only text joins; joined inputs come in runs of ≥ 2
    /// (no one-key paste); runs are maximal; a trailing plain Enter never
    /// joins; with < 2 text inputs nothing changes. The builder then emits
    /// inputs in order, one paste per joined run (property-tested at L1).
    #[kani::proof]
    #[kani::unwind(8)]
    fn coalesce_plan() {
        let text: [bool; 6] = kani::any();
        let n: u8 = kani::any();
        kani::assume(n <= 6);
        let n = usize::from(n);
        let text = &text[..n];
        let trailing: bool = kani::any();
        kani::assume(!trailing || text.last() == Some(&true));
        let mut join = [false; 6];
        let any = win32::paste_runs(text, trailing, &mut join[..n]);
        let count = text.iter().filter(|&&t| t).count();
        let eligible = |i: usize| text[i] && !(trailing && i + 1 == n);
        for i in 0..n {
            if join[i] {
                assert!(text[i], "only text joins");
                assert!(
                    (i > 0 && join[i - 1]) || (i + 1 < n && join[i + 1]),
                    "no one-key run"
                );
                assert!(count >= 2);
            }
            if count >= 2
                && eligible(i)
                && ((i > 0 && eligible(i - 1)) || (i + 1 < n && eligible(i + 1)))
            {
                assert!(join[i], "runs are maximal");
            }
        }
        if trailing {
            assert!(!join[n - 1], "trailing Enter stays a key");
        }
        assert_eq!(any, join[..n].contains(&true));
    }

    /// Invariant 8b (L4): any 3 units: a joined character is never a lone
    /// surrogate and the pending state stays a high half.
    #[kani::proof]
    #[kani::unwind(4)]
    fn surrogate_join_is_valid() {
        let units: [u16; 3] = kani::any();
        let mut r = Records::new();
        for unit in units {
            let rec = KeyRecord {
                key_down: true,
                repeat: 1,
                virtual_key: 0x41,
                unit,
                ..KeyRecord::default()
            };
            if let Some((c, _)) = r.text(&rec) {
                let u = c as u32;
                assert!(!(0xD800..=0xDFFF).contains(&u));
            }
            r.check();
        }
    }
}
