//! Examples (L0). Properties are in `verify.rs`.

use core::fmt::Write as _;
use core::time::Duration;

use crate::verify::{all, run};
use crate::win32::{self, KeyRecord, Records, key_from_record, state, vk};
use crate::{
    Decoder, ESC_TIMEOUT, Input, KeyCode, KeyEvent, MAX_PASTE, Mods, PASTE_END, Report,
    SEQ_TIMEOUT, Step, normalize_newlines,
};

fn k(code: KeyCode, mods: Mods) -> Input {
    Input::Key(KeyEvent::new(code, mods))
}

fn p(code: KeyCode) -> Input {
    k(code, Mods::NONE)
}

fn c(ch: char) -> Input {
    p(KeyCode::Char(ch))
}

/// Bursts with a gap (every wait expired) between them.
fn gapped(bursts: &[&[u8]]) -> Vec<Input> {
    run(bursts, true, MAX_PASTE, true)
}

const T0: Duration = Duration::from_secs(1);

#[test]
fn never_waits() {
    let mut d = Decoder::new();
    // A lone Esc waits ESC_TIMEOUT, then is the Esc key.
    d.extend(b"\x1b");
    assert_eq!(
        d.next(T0),
        Step::NeedMore {
            deadline: Some(T0 + ESC_TIMEOUT)
        }
    );
    assert!(!d.ready(), "nothing new: no busy loop");
    d.expire(T0 + ESC_TIMEOUT);
    assert_eq!(d.next(T0 + ESC_TIMEOUT), Step::Input(p(KeyCode::Esc)));
    assert_eq!(d.deadline(), None);
    // Esc then the rest of the sequence before the gap: one key.
    d.extend(b"\x1b");
    assert!(matches!(d.next(T0), Step::NeedMore { .. }));
    d.extend(b"[A");
    assert_eq!(d.next(T0), Step::Input(p(KeyCode::Up)));
    // A split UTF-8 character waits the sequence timeout.
    d.extend(&[0xc3]);
    assert_eq!(
        d.next(T0),
        Step::NeedMore {
            deadline: Some(T0 + SEQ_TIMEOUT)
        }
    );
    d.extend(&[0xa9]);
    assert_eq!(d.next(T0), Step::Input(c('é')));
    // Mouse reports are consumed.
    d.extend(b"\x1b[<0;10;5M\x1b[M !!x");
    assert_eq!(d.next(T0), Step::Input(c('x')));
    assert_eq!(d.next(T0), Step::NeedMore { deadline: None });
}

#[test]
fn gap_is_where_the_bytes_stopped() {
    // ESC, its deadline passes, then `[` arrives before the caller decodes:
    // the gap is before `[`, so Esc then `[` (as a blocking read gives).
    let mut d = Decoder::new();
    d.extend(b"\x1b");
    assert!(matches!(d.next(T0), Step::NeedMore { .. }));
    d.expire(T0 + ESC_TIMEOUT);
    d.extend(b"[");
    assert_eq!(d.next(T0), Step::Input(p(KeyCode::Esc)));
    assert_eq!(d.next(T0), Step::Input(c('[')));
}

#[test]
fn expire_waits_for_its_own_deadline() {
    let mut d = Decoder::new();
    d.extend(b"\x1b[");
    assert_eq!(
        d.next(T0),
        Step::NeedMore {
            deadline: Some(T0 + SEQ_TIMEOUT)
        }
    );
    d.expire(T0 + ESC_TIMEOUT);
    assert_eq!(
        d.next(T0),
        Step::NeedMore {
            deadline: Some(T0 + SEQ_TIMEOUT)
        },
        "still waiting"
    );
    d.extend(b"A");
    assert_eq!(d.next(T0), Step::Input(p(KeyCode::Up)));
}

#[test]
fn spare_and_commit() {
    let mut d = Decoder::new();
    let buf = d.spare(16);
    buf[..3].copy_from_slice(b"ab\x1b");
    d.commit(3);
    assert_eq!(d.buffered(), 3);
    assert_eq!(d.next(T0), Step::Input(c('a')));
    assert_eq!(d.next(T0), Step::Input(c('b')));
    // An uncommitted spare is discarded, never decoded.
    let _ = d.spare(8);
    assert!(matches!(d.next(T0), Step::NeedMore { deadline: Some(_) }));
    d.check();
}

#[test]
fn compacts_consumed_bytes() {
    let mut d = Decoder::new();
    for _ in 0..if cfg!(miri) { 500 } else { 10_000 } {
        d.extend(b"ab");
        assert!(matches!(d.next(T0), Step::Input(_)));
        assert!(matches!(d.next(T0), Step::Input(_)));
    }
    assert!(d.kept() < 64, "consumed bytes are dropped: {}", d.kept());
}

#[test]
fn paste_spans_reads_and_never_times_out() {
    let mut d = Decoder::new();
    d.extend(b"\x1b[200~hel");
    assert_eq!(d.next(T0), Step::NeedMore { deadline: None });
    d.expire(T0 * 100);
    d.extend(b"lo");
    assert_eq!(d.next(T0), Step::NeedMore { deadline: None });
    d.extend(b"\x1b[20");
    assert_eq!(d.next(T0), Step::NeedMore { deadline: None });
    d.extend(b"1~x");
    assert_eq!(d.next(T0), Step::Input(Input::Paste("hello".into())));
    assert_eq!(d.next(T0), Step::Input(c('x')));
    assert!(!d.ready());
}

#[test]
fn colored_paste_is_scanned_once() {
    let line = "\x1b[31merror\x1b[0m: x\r\n";
    let body = line.repeat(if cfg!(miri) { 1 << 8 } else { 1 << 14 });
    let mut d = Decoder::new();
    d.extend(b"\x1b[200~");
    for chunk in body.as_bytes().chunks(4096) {
        d.extend(chunk);
        assert_eq!(d.next(T0), Step::NeedMore { deadline: None });
    }
    d.extend(PASTE_END);
    assert_eq!(
        d.next(T0),
        Step::Input(Input::Paste(body.replace("\r\n", "\n")))
    );
}

#[test]
fn paste_over_the_budget_is_cut() {
    const MAX: usize = if cfg!(miri) { 1 << 13 } else { 1 << 16 };
    let mut d = Decoder::with_max_paste(MAX);
    d.extend(b"\x1b[200~");
    let chunk = [b'x'; 4096];
    for _ in 0..(MAX / chunk.len()) * 2 {
        d.extend(&chunk);
        assert_eq!(d.next(T0), Step::NeedMore { deadline: None });
        assert!(d.kept() <= MAX + 4096 + 16, "bounded: {}", d.kept());
    }
    d.extend(b"yy\x1b[20");
    assert_eq!(d.next(T0), Step::NeedMore { deadline: None });
    d.extend(b"1~z");
    let Step::Input(Input::Paste(text)) = d.next(T0) else {
        panic!("a paste")
    };
    assert_eq!(text.len(), MAX);
    assert!(text.bytes().all(|b| b == b'x'));
    assert_eq!(d.next(T0), Step::Input(c('z')));
}

#[test]
fn bracketed_paste() {
    assert_eq!(
        all(b"\x1b[200~hello\r\nworld\x1b[201~!"),
        [Input::Paste("hello\nworld".into()), c('!')]
    );
    assert_eq!(
        gapped(&[b"\x1b[200~a\x1b[2", b"01x\x1b[20", b"1~"]),
        [Input::Paste("a\x1b[201x".into())]
    );
    assert_eq!(
        all(b"\x1b[200~\xff\x1b[201~"),
        [Input::Paste("\u{fffd}".into())]
    );
}

#[test]
fn arrows_and_modified_csi() {
    assert_eq!(
        all(b"\x1b[A\x1b[1;5C\x1b[1;3D\x1bOB\x1b[1;9D"),
        [
            p(KeyCode::Up),
            k(KeyCode::Right, Mods::CTRL),
            k(KeyCode::Left, Mods::ALT),
            p(KeyCode::Down),
            k(KeyCode::Left, Mods::SUPER)
        ]
    );
}

#[test]
fn lone_esc_is_disambiguated_by_gap() {
    assert_eq!(gapped(&[b"\x1b", b"a"]), [p(KeyCode::Esc), c('a')]);
    assert_eq!(all(b"\x1ba"), [k(KeyCode::Char('a'), Mods::ALT)]);
    assert_eq!(all(b"\x1b"), [p(KeyCode::Esc)]);
    assert_eq!(all(b"\x1b\x1b"), [k(KeyCode::Esc, Mods::ALT)]);
    assert_eq!(all(b"\x1b\x1b[A"), [k(KeyCode::Up, Mods::ALT)]);
    assert_eq!(
        gapped(&[b"\x1bO", b"x"]),
        [k(KeyCode::Char('O'), Mods::ALT), c('x')]
    );
}

#[test]
fn truncated_csi_is_dropped_not_misread() {
    assert_eq!(gapped(&[b"\x1b[1;", b"q"]), [c('q')]);
}

#[test]
fn ctrl_bytes() {
    assert_eq!(
        all(b"\x01\x17\x00\x1c\x08\n\x7f"),
        [
            k(KeyCode::Char('a'), Mods::CTRL),
            k(KeyCode::Char('w'), Mods::CTRL),
            k(KeyCode::Char(' '), Mods::CTRL),
            k(KeyCode::Char('\\'), Mods::CTRL),
            k(KeyCode::Char('h'), Mods::CTRL),
            k(KeyCode::Char('j'), Mods::CTRL),
            p(KeyCode::Backspace),
        ]
    );
    assert_eq!(
        all(b"\x1b\x7f\x1b\r"),
        [
            k(KeyCode::Backspace, Mods::ALT),
            k(KeyCode::Enter, Mods::ALT)
        ]
    );
}

#[test]
fn tilde_and_function_keys() {
    assert_eq!(
        all(b"\x1b[3~\x1b[1~\x1b[4~\x1b[5~\x1b[6;5~\x1b[3;3~\x1b[Z\x1b[2~\x1b[2;2~"),
        [
            p(KeyCode::Delete),
            p(KeyCode::Home),
            p(KeyCode::End),
            p(KeyCode::PageUp),
            k(KeyCode::PageDown, Mods::CTRL),
            k(KeyCode::Delete, Mods::ALT),
            k(KeyCode::Tab, Mods::SHIFT),
            p(KeyCode::Insert),
            k(KeyCode::Insert, Mods::SHIFT),
        ]
    );
    let f: Vec<Input> = (1..=20).map(|n| p(KeyCode::F(n))).collect();
    assert_eq!(
        all(b"\x1bOP\x1bOQ\x1bOR\x1bOS\x1b[15~\x1b[17~\x1b[18~\x1b[19~\x1b[20~\x1b[21~\x1b[23~\x1b[24~\x1b[25~\x1b[26~\x1b[28~\x1b[29~\x1b[31~\x1b[32~\x1b[33~\x1b[34~"),
        f
    );
    assert_eq!(
        all(b"\x1b[11~\x1b[13~\x1b[14~"),
        [p(KeyCode::F(1)), p(KeyCode::F(3)), p(KeyCode::F(4))]
    );
    assert_eq!(
        all(b"\x1b[1;5P\x1b[1;2Q\x1b[1;3S\x1bO5P"),
        [
            k(KeyCode::F(1), Mods::CTRL),
            k(KeyCode::F(2), Mods::SHIFT),
            k(KeyCode::F(4), Mods::ALT),
            k(KeyCode::F(1), Mods::CTRL),
        ]
    );
    assert_eq!(
        all(b"\x1b[57376u\x1b[57387;5u"),
        [p(KeyCode::F(13)), k(KeyCode::F(24), Mods::CTRL)]
    );
}

#[test]
fn kitty_csi_u() {
    // Enter variants are all distinct; release events dropped.
    assert_eq!(
        all(b"\x1b[13u\x1b[13;2u\x1b[13;5u\x1b[13;3u\x1b[13;2:3u\x1b[27u\x1b[9;2u\x1b[127;5u"),
        [
            p(KeyCode::Enter),
            k(KeyCode::Enter, Mods::SHIFT),
            k(KeyCode::Enter, Mods::CTRL),
            k(KeyCode::Enter, Mods::ALT),
            p(KeyCode::Esc),
            k(KeyCode::Tab, Mods::SHIFT),
            k(KeyCode::Backspace, Mods::CTRL),
        ]
    );
    // Shift rule: folded into the character without Ctrl/Super, kept with them.
    assert_eq!(
        all(b"\x1b[97;2u\x1b[97:65;2u\x1b[49:33;2u\x1b[49;2u\x1b[97;6u\x1b[97;5u\x1b[97;4u\x1b[97;9u"),
        [
            c('A'),
            c('A'),
            c('!'),
            k(KeyCode::Char('1'), Mods::SHIFT),
            k(KeyCode::Char('a'), Mods::CTRL | Mods::SHIFT),
            k(KeyCode::Char('a'), Mods::CTRL),
            k(KeyCode::Char('A'), Mods::ALT),
            k(KeyCode::Char('a'), Mods::SUPER),
        ]
    );
    // Repeat counts as a press; event type on legacy finals; caps/num lock ignored.
    assert_eq!(
        all(b"\x1b[97;5:2u\x1b[1;5:3A\x1b[1;5:1A\x1b[97;69u\x1b[97;133u"),
        [
            k(KeyCode::Char('a'), Mods::CTRL),
            k(KeyCode::Up, Mods::CTRL),
            k(KeyCode::Char('a'), Mods::CTRL),
            k(KeyCode::Char('a'), Mods::CTRL)
        ]
    );
    // Keypad, unmapped functional keys (left shift 57441) dropped.
    assert_eq!(
        all(b"\x1b[57399u\x1b[57414u\x1b[57441;2u\x1b[57419;5u"),
        [c('0'), p(KeyCode::Enter), k(KeyCode::Up, Mods::CTRL)]
    );
    // modifyOtherKeys.
    assert_eq!(
        all(b"\x1b[27;2;13~\x1b[27;5;13~\x1b[27;6;65~\x1b[127:127;1u"),
        [
            k(KeyCode::Enter, Mods::SHIFT),
            k(KeyCode::Enter, Mods::CTRL),
            k(KeyCode::Char('a'), Mods::CTRL | Mods::SHIFT),
            p(KeyCode::Backspace)
        ]
    );
}

#[test]
fn focus_and_replies() {
    assert_eq!(
        all(b"\x1b[I\x1b[O\x1b[?2004;2$y\x1b[?62;22c\x1b[?c\x1b[?15u\x1b[12;40R\x1b[?3;4;1R\x1b[>1;2c\x1b[2;3$yx"),
        [
            Input::Focus(true),
            Input::Focus(false),
            Input::Report(Report::Mode { mode: 2004, value: 2 }),
            Input::Report(Report::Attributes(vec![62, 22])),
            Input::Report(Report::Attributes(vec![])),
            Input::Report(Report::KittyFlags(15)),
            Input::Report(Report::CursorPosition { row: 12, col: 40 }),
            Input::Report(Report::CursorPosition { row: 3, col: 4 }),
            c('x'),
        ]
    );
}

#[test]
fn utf8() {
    assert_eq!(all("é👍".as_bytes()), [c('é'), c('👍')]);
    assert_eq!(all("\x1bé".as_bytes()), [k(KeyCode::Char('é'), Mods::ALT)]);
    assert_eq!(all(b"\xffa"), [c('a')]);
    assert_eq!(all(b"\xe1ab"), [c('a'), c('b')]);
    assert_eq!(all(b"\xe1\x81ab"), [c('a'), c('b')]);
    assert_eq!(
        all(b"\xed\xa0\x80a\xe0\x80\x80b"),
        [c('a'), c('b')],
        "surrogates and overlongs dropped whole"
    );
}

#[test]
fn newline_normalization() {
    assert_eq!(normalize_newlines(b"a\r\nb\rc\r"), "a\nb\nc\n");
    assert_eq!(normalize_newlines(b"plain"), "plain");
    assert_eq!(normalize_newlines(b"\r\n\r\n"), "\n\n");
}

#[test]
fn overlong_csi_is_dropped() {
    let mut seq = b"\x1b[".to_vec();
    seq.extend(std::iter::repeat_n(b'1', 200));
    seq.extend(b"Ax");
    assert_eq!(all(&seq), [c('x')]);
}

// ── win32-input-mode in the byte stream ────────────────────────────────────

/// What conhost makes of `CSI 200~ é😀A CR CSI 201~ z` in win32-input-mode: the
/// marks and what no key types are text, a character off the first plane is
/// typed with Alt and the number pad, and the rest are keys of a keyboard.
#[test]
fn a_paste_as_records_is_one_paste() {
    // (Key, character, down, modifiers.)
    let mut keys = Vec::new();
    let mark = |n: &str| -> Vec<_> {
        let chars = format!("\x1b[{n}~").into_bytes().into_iter();
        chars.map(|b| (0, u32::from(b), 1, 0)).collect()
    };
    keys.extend(mark("200"));
    keys.extend([(0, 0xe9, 1, 0), (0, 0xe9, 0, 0)]);
    for half in [0xd83d, 0xde00] {
        keys.extend([(18, 0, 1, 2), (102, 0, 1, 2), (102, 0, 0, 2)]);
        keys.push((18, half, 0, 0));
    }
    keys.extend([(16, 0, 1, 16), (65, 65, 1, 16), (65, 65, 0, 16)]);
    keys.extend([(13, 13, 1, 0), (13, 13, 0, 0)]);
    keys.extend(mark("201"));
    keys.push((90, 122, 1, 0));
    let mut text = String::new();
    for (vk, unit, down, state) in keys {
        let _ = write!(text, "\x1b[{vk};1;{unit};{down};{state};1_");
    }
    let whole = [Input::Paste("\u{e9}\u{1f600}A\n".to_owned()), c('z')];
    // However it is cut into reads.
    for cut in 0..text.len() {
        let mut d = Decoder::new();
        let mut got = Vec::new();
        for part in [&text[..cut], &text[cut..]] {
            d.extend(part.as_bytes());
            while let Step::Input(i) = d.next(Duration::ZERO) {
                got.push(i);
            }
        }
        assert_eq!(got, whole, "cut at {cut}");
    }
}

#[test]
fn records_and_synthesized_text() {
    assert_eq!(
        all(b"\x1b[13;28;13;1;16;1_\x1b[13;28;13;0;16;1_\x1b[88;45;120;1;2;1_\x1b[37;75;0;1;264;1_\x1b[81;16;64;1;9;1_\x1b[65;30;97;1;0_"),
        [k(KeyCode::Enter, Mods::SHIFT), k(KeyCode::Char('x'), Mods::ALT), k(KeyCode::Left, Mods::CTRL), c('@'), c('a')],
        "key-ups skipped; AltGr is the character; repeat defaults to 1"
    );
    // vk 0: `ESC [ 1 3 ; 2 u` typed as characters by the host.
    let mut text = String::new();
    for ch in "\x1b[13;2u".chars() {
        let _ = write!(text, "\x1b[0;0;{};1;0;1_", u32::from(ch));
    }
    assert_eq!(all(text.as_bytes()), [k(KeyCode::Enter, Mods::SHIFT)]);
    // Synthesized text precedes a later physical key; repeat counts.
    assert_eq!(
        all(b"\x1b[0;0;97;1;0;1_\x1b[13;28;13;1;0;1_\x1b[88;45;120;1;0;3_"),
        [c('a'), p(KeyCode::Enter), c('x'), c('x'), c('x')]
    );
    // A record split across reads waits for the rest.
    assert_eq!(
        gapped(&[b"\x1b[88;45;1", b"20;1;2;1_"]),
        "20;1;2;1_".chars().map(c).collect::<Vec<_>>(),
        "a gap inside drops the sequence; the rest is typed text"
    );
    assert_eq!(
        run(&[b"\x1b[88;45;1", b"20;1;0;1_"], false, MAX_PASTE, true),
        [c('x')]
    );
    // Surrogate halves in two records.
    assert_eq!(
        all(b"\x1b[0;0;55357;1;0;1_\x1b[0;0;56397;1;0;1_"),
        [c('👍')]
    );
}

// ── console records ────────────────────────────────────────────────────────

#[expect(
    clippy::unnecessary_wraps,
    reason = "compared with `key_from_record` results"
)]
fn key(code: KeyCode, mods: Mods) -> Option<KeyEvent> {
    Some(KeyEvent::new(code, mods))
}

#[test]
fn named_keys_keep_all_modifiers() {
    use state::{LEFT_CTRL_PRESSED, RIGHT_CTRL_PRESSED, SHIFT_PRESSED};
    assert_eq!(
        key_from_record(vk::RETURN, Some('\r'), 0),
        key(KeyCode::Enter, Mods::NONE)
    );
    assert_eq!(
        key_from_record(vk::RETURN, Some('\r'), SHIFT_PRESSED),
        key(KeyCode::Enter, Mods::SHIFT)
    );
    assert_eq!(
        key_from_record(vk::RETURN, Some('\n'), LEFT_CTRL_PRESSED),
        key(KeyCode::Enter, Mods::CTRL)
    );
    assert_eq!(
        key_from_record(vk::LEFT, None, RIGHT_CTRL_PRESSED | SHIFT_PRESSED),
        key(KeyCode::Left, Mods::CTRL | Mods::SHIFT)
    );
    assert_eq!(
        key_from_record(vk::BACK, Some('\x7f'), LEFT_CTRL_PRESSED),
        key(KeyCode::Backspace, Mods::CTRL)
    );
    assert_eq!(
        key_from_record(vk::ESCAPE, Some('\x1b'), 0),
        key(KeyCode::Esc, Mods::NONE)
    );
    assert_eq!(key_from_record(vk::SHIFT, None, SHIFT_PRESSED), None);
    assert_eq!(
        key_from_record(vk::F1, None, 0),
        key(KeyCode::F(1), Mods::NONE)
    );
    assert_eq!(
        key_from_record(vk::F24, None, SHIFT_PRESSED),
        key(KeyCode::F(24), Mods::SHIFT)
    );
    assert_eq!(
        key_from_record(vk::INSERT, None, 0),
        key(KeyCode::Insert, Mods::NONE)
    );
}

#[test]
fn characters_and_chords() {
    use state::{LEFT_ALT_PRESSED, LEFT_CTRL_PRESSED, RIGHT_ALT_PRESSED, SHIFT_PRESSED};
    assert_eq!(
        key_from_record(0x41, Some('A'), SHIFT_PRESSED),
        key(KeyCode::Char('A'), Mods::NONE)
    );
    assert_eq!(
        key_from_record(0x43, Some('\x03'), LEFT_CTRL_PRESSED),
        key(KeyCode::Char('c'), Mods::CTRL)
    );
    assert_eq!(
        key_from_record(0x41, Some('\x01'), LEFT_CTRL_PRESSED | SHIFT_PRESSED),
        key(KeyCode::Char('a'), Mods::CTRL | Mods::SHIFT)
    );
    assert_eq!(
        key_from_record(0x46, Some('f'), LEFT_ALT_PRESSED),
        key(KeyCode::Char('f'), Mods::ALT)
    );
    assert_eq!(
        key_from_record(0x51, Some('@'), RIGHT_ALT_PRESSED | LEFT_CTRL_PRESSED),
        key(KeyCode::Char('@'), Mods::NONE),
        "AltGr"
    );
    assert_eq!(
        key_from_record(0x42, None, LEFT_ALT_PRESSED | LEFT_CTRL_PRESSED),
        key(KeyCode::Char('b'), Mods::ALT | Mods::CTRL)
    );
    assert_eq!(
        key_from_record(0x20, Some(' '), LEFT_CTRL_PRESSED),
        key(KeyCode::Char(' '), Mods::CTRL)
    );
    assert_eq!(
        key_from_record(0xDD, Some('\x1d'), LEFT_CTRL_PRESSED),
        key(KeyCode::Char(']'), Mods::CTRL)
    );
    assert_eq!(
        key_from_record(0x32, Some('\0'), LEFT_CTRL_PRESSED),
        key(KeyCode::Char(' '), Mods::CTRL)
    );
    assert_eq!(key_from_record(0xDE, None, 0), None, "dead key");
}

#[test]
fn records_translate_with_state() {
    let mut r = Records::new();
    let down = |vk: u16, unit: u16| KeyRecord {
        key_down: true,
        repeat: 1,
        virtual_key: vk,
        unit,
        ..KeyRecord::default()
    };
    assert_eq!(r.key(&down(0, 0xD83D)), None);
    assert_eq!(
        r.key(&down(0, 0xDC4D)),
        Some((KeyEvent::plain(KeyCode::Char('👍')), 1))
    );
    assert_eq!(
        r.key(&KeyRecord {
            key_down: false,
            ..down(0x41, 97)
        }),
        None,
        "key-up"
    );
    // Alt+Numpad: the Alt key-up carries the composed character.
    assert_eq!(
        r.key(&KeyRecord {
            key_down: false,
            ..down(vk::MENU, 0xe9)
        }),
        Some((KeyEvent::plain(KeyCode::Char('é')), 1))
    );
    let mut out = Vec::new();
    r.push(
        &KeyRecord {
            repeat: 500,
            ..down(0x41, 97)
        },
        &mut out,
    );
    assert_eq!(out.len(), 64, "repeat clamped");
    assert_eq!(r.text(&down(vk::SHIFT, 0)), None);
    r.check();
}

#[test]
fn bursts_become_pastes() {
    let mut q = vec![c('a'), p(KeyCode::Enter), c('b'), p(KeyCode::Tab), c('c')];
    win32::coalesce_paste(&mut q);
    assert_eq!(q, [Input::Paste("a\nb\tc".into())]);
    let mut q = vec![c('x'), p(KeyCode::Left), c('l'), c('s'), p(KeyCode::Enter)];
    win32::coalesce_paste(&mut q);
    assert_eq!(
        q,
        [
            c('x'),
            p(KeyCode::Left),
            Input::Paste("ls".into()),
            p(KeyCode::Enter)
        ]
    );
    let mut q = vec![p(KeyCode::Enter)];
    win32::coalesce_paste(&mut q);
    assert_eq!(q, [p(KeyCode::Enter)]);
    assert!(win32::wants_more(&[c('a'), p(KeyCode::Enter)], true));
    assert!(!win32::wants_more(&[c('a'), p(KeyCode::Enter)], false));
}

/// The arithmetic UTF-8 decoder agrees with `std` on what is valid; `bytes`
/// that are not give at most `most` keys.
fn agrees_with_std(bytes: &[u8], most: Option<usize>) {
    let got = all(bytes);
    if let Ok(s) = core::str::from_utf8(bytes) {
        assert_eq!(got, s.chars().map(c).collect::<Vec<_>>(), "{bytes:x?}");
    } else if let Some(most) = most {
        assert!(got.len() <= most, "{bytes:x?} → {got:?}");
    }
}

/// Miri samples; a normal run is exhaustive.
const UTF8_STEP: usize = if cfg!(miri) { 37 } else { 1 };

/// Every 2-byte input.
#[test]
fn utf8_of_2_matches_std() {
    for a in 0x80..=0xffu8 {
        for b in (0..=0xffu8).step_by(UTF8_STEP) {
            agrees_with_std(&[a, b], (0xc2..=0xdf).contains(&a).then_some(1));
        }
    }
}

/// Every 3-byte form whose continuations are in range.
#[test]
fn utf8_of_3_matches_std() {
    for a in 0xe0..=0xf4u8 {
        for b in 0x80..=0xbfu8 {
            for d in (0x80..=0xbfu8).step_by(UTF8_STEP) {
                agrees_with_std(&[a, b, d], (a < 0xf0).then_some(0));
            }
        }
    }
}

/// The same for 4 bytes, with a sample of the last continuation.
#[test]
fn utf8_of_4_matches_std() {
    for a in 0xf0..=0xf4u8 {
        for b in 0x80..=0xbfu8 {
            for d in (0x80..=0xbfu8).step_by(UTF8_STEP) {
                for e in [0x80, 0x9f, 0xbf] {
                    agrees_with_std(&[a, b, d, e], Some(0));
                }
            }
        }
    }
}
