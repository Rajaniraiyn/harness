//! See src/parity.blood.
use edit::{Action, BufferRows, Editor, Outcome, Rows, Suggestion};
use paint::{Caps, Painter, Size, Span, Style, View};
use std::io::Write;
use std::time::Duration;
struct Rng(u64);
impl Rng { fn next(&mut self, n: u64) -> u64 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; (self.0 >> 11) % n } }
const C: [&str; 20] = ["a","_"," ","b","/","@","@","\\","é","e","\u{301}","👍","你","\t","\u{200d}","🇦","🇧","Z","9","#"];
fn action(r: &mut Rng) -> Action {
    use Action::*;
    match r.next(60) {
        0..=15 => Insert(C[r.next(20) as usize].chars().next().unwrap()),
        16 | 17 => { let (a,b,c) = (r.next(20),r.next(20),r.next(20)); InsertText(format!("{}\r\n{}{}", C[a as usize], C[b as usize], C[c as usize])) }
        18 => Newline, 19|20 => Accept, 21 => MoveLeft, 22 => MoveRight, 23 => MoveWordLeft, 24 => MoveWordRight,
        25 => MoveLineStart, 26 => MoveLineEnd, 27|28 => MoveUp, 29|30 => MoveDown, 31 => PageUp, 32 => PageDown,
        33 => MoveBufStart, 34 => MoveBufEnd, 35|36 => DeleteLeft, 37 => DeleteRight, 38 => KillWordLeft, 39 => KillWordRight,
        40 => KillToLineStart, 41 => KillToLineEnd, 42|43 => Yank, 44|45 => YankPop, 46..=48 => Undo, 49|50 => Redo,
        51 => Transpose, 52 => HistoryPrev, 53 => HistoryNext, 54|55 => HistorySearch, 56|57 => Complete, 58 => CompletePrev, _ => Dismiss,
    }
}
fn edits(mut r: Rng, steps: usize) {
    let mut e = Editor::new(); let mut rows = BufferRows { page: 2 };
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for i in 0..steps {
        offer(&mut e, &mut r);
        let act = action(&mut r);
        let o = e.apply_with(act, &mut rows);
        let name = outcome(&o);
        write!(out, "{i} {name} {} [{}]", e.cursor(), e.text()).unwrap();
        for t in e.tokens() { write!(out, " {}-{}{}", t.range().start, t.range().end, t.label()).unwrap() }
        if let Some(m) = e.menu() { write!(out, " menu {} {} {} {}", m.items().len(), m.selected(), m.top(), m.start()).unwrap() }
        if let Some(s) = e.search() { write!(out, " search [{}] {}", s.query(), s.failed()).unwrap(); if let Some((h,p)) = s.hit() { write!(out, " {h}@{p}").unwrap() } }
        writeln!(out).unwrap();
        if matches!(o, Outcome::Submit(_)) { e.new_line() }
    }
    out.write_all(&e.history().to_bytes()).unwrap();
}

fn outcome(o: &Outcome) -> &'static str {
    match o {
        Outcome::Nothing => "nothing", Outcome::Moved => "moved", Outcome::Changed => "changed", Outcome::Bell => "bell",
        Outcome::Completed(_) => "completed", Outcome::Submit(_) => "submit", Outcome::Interrupt => "interrupt",
        Outcome::Eof => "eof", Outcome::Suspend => "suspend", _ => "clear",
    }
}
fn offer(e: &mut Editor, r: &mut Rng) {
    let Some(key) = e.wants_suggestions() else { return };
    let (t, at) = (e.text().as_bytes(), e.cursor());
    let mut from = at;
    while from > 0 && t[from - 1] != b'@' && t[from - 1] != b' ' { from -= 1 }
    if from > 0 && t[from - 1] == b'@' {
        let n = r.next(9);
        let items = (0..n).map(|k| {
            Suggestion::labelled(if k % 2 == 0 { format!("@src/f{k}.rs ") } else { format!("@dir{k}/") }, format!("l{k}"))
                .detail(if k % 3 == 0 { String::new() } else { format!("src/你é/long{k}/") })
                .marks(vec![1], vec![0, 4, 9])
                .token(format!("@t{k}"))
        }).collect();
        e.set_suggestions(key, from - 1, items);
    }
}
struct Vertical<'a>(&'a mut Painter, Size);
impl Rows for Vertical<'_> {
    fn move_rows(&mut self, text: &str, tokens: &[edit::Token], cursor: usize, rows: usize, up: bool) -> Option<usize> {
        let view = View { prompt: "> ", text, cursor, tokens: &labels(tokens), ..View::default() };
        self.0.vertical(&view, self.1, rows, up)
    }
    fn page_rows(&self) -> usize { self.0.page_rows(self.1) }
}
fn labels(t: &[edit::Token]) -> Vec<paint::Token<'_>> {
    t.iter().map(|t| paint::Token { range: t.range(), label: t.label() }).collect()
}
fn style(on: bool) -> Style { if on { Style::PLAIN.dim() } else { Style::PLAIN } }
fn paints(mut r: Rng, steps: usize) {
    let mut e = Editor::new();
    let color = r.next(4) > 0;
    let mut p = Painter::new(Caps { color, reflow: r.next(4) > 0, ..Caps::ALL });
    let mut size = Size::new(20, 8);
    let mut live = String::new();
    let mut out = Vec::new();
    for i in 0..steps {
        if r.next(12) == 0 { let c = 1 + r.next(40); size = Size::new(c as u16, 1 + r.next(14) as u16) }
        offer(&mut e, &mut r);
        let a = action(&mut r);
        let o = e.apply_with(a, &mut Vertical(&mut p, size));
        write!(out, "\n{i} {} {}\n", outcome(&o), e.cursor()).unwrap();
        match r.next(6) {
            0 => live.clear(),
            1..=3 => for _ in 0..r.next(12) { live.push_str(C[r.next(20) as usize]) },
            _ => {}
        }
        let n = r.next(8).saturating_sub(4);
        let texts: Vec<(String, String)> = (0..n).map(|k| (format!("n{k} "), format!("{} some words that are long", C[r.next(20) as usize]))).collect();
        let notes: Vec<[Span<'_>; 2]> = texts.iter().enumerate().map(|(k, (a, b))| [Span::new(a, style(true)), Span::new(b, if k == 1 { Style::PLAIN.bold() } else { Style::PLAIN })]).collect();
        let live_style = style(r.next(20) == 0);
        if r.next(9) == 0 {
            let (a, b) = (r.next(20), r.next(20));
            let s = format!("said {}{} and a bit more", C[a as usize], C[b as usize]);
            p.print_above(&[Span::new(&s, style(r.next(2) == 0))]);
        }
        match r.next(40) {
            0 => p.leave(&mut out),
            1 => p.clear_screen(&mut out),
            2 => p.command_done(Some(r.next(3) as i32)),
            3 => p.invalidate(),
            _ => {}
        }
        let submitted = matches!(o, Outcome::Submit(_));
        {
            let tokens = labels(e.tokens());
            let items: Vec<paint::Item<'_>> = e.menu().map_or_else(Vec::new, |m| m.items().iter().map(|s| paint::Item { label: &s.label, detail: &s.detail, label_marks: &s.label_marks, detail_marks: &s.detail_marks }).collect());
            let menu = e.menu().map(|m| paint::Menu { items: &items, selected: m.selected(), top: m.top(), start: m.start() });
            let mut view = View { prompt: "> ", text: e.text(), cursor: e.cursor(), tokens: &tokens, placeholder: "message", ..View::default() };
            if submitted { p.finish(&view, size, &mut out) } else {
                view.menu = menu; view.notes = &notes; view.live = Span::new(&live, live_style);
                p.frame(&view, size, &mut out);
            }
        }
        if submitted { e.new_line() }
    }
    std::io::stdout().write_all(&out).unwrap();
}
fn sequences() -> Vec<String> {
    let mut all: Vec<String> = (0..128u8).map(|k| (k as char).to_string()).collect();
    for k in 0..128u8 { all.push(format!("\x1b{}", k as char)) }
    for m in 1..17 {
        for f in ["A", "B", "C", "D", "H", "F"] { all.push(format!("\x1b[1;{m}{f}")) }
        for n in [1, 3, 4, 5, 6, 7, 8] { all.push(format!("\x1b[{n};{m}~")) }
        for k in [9, 13, 27, 32, 45, 47, 55, 95, 97, 98, 99, 100, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110, 112, 114, 116, 117, 119, 121, 122, 127, 233] {
            all.push(format!("\x1b[{k};{m}u"));
            all.push(format!("\x1b[27;{m};{k}~"));
        }
    }
    for f in ["A", "B", "C", "D", "H", "F"] { all.push(format!("\x1b[{f}")); all.push(format!("\x1bO{f}")) }
    for s in ["é你👍", "\x1b[200~a\rb\r\nc\x1b[31md\x1b[201~x", "\x1b[I", "\x1b[O", "\x1b[?1u"] { all.push(s.into()) }
    all
}
fn keys() {
    for (i, s) in sequences().iter().enumerate() {
        print!("{i}:");
        let mut d = vt::Decoder::new();
        d.extend(s.as_bytes());
        let mut now = Duration::from_nanos(1);
        for _ in 0..3 {
            while let vt::Step::Input(input) = d.next(now) {
                let a = match input { vt::Input::Key(k) => edit::default_action(k), vt::Input::Paste(t) => Action::InsertText(t), _ => continue };
                match a { Action::Ignore => {} Action::Insert(c) => print!(" Insert {c}"), Action::InsertText(t) => print!(" InsertText {t}"), a => print!(" {a:?}") }
            }
            now += Duration::from_secs(10);
            d.expire(now);
        }
        println!();
    }
}
fn widths(mut r: Rng, steps: usize) {
    for _ in 0..steps {
        let s: String = (0..1 + r.next(6)).map(|_| C[r.next(20) as usize]).collect();
        print!("[{s}]");
        for (i, g) in text::grapheme_indices(&s) { print!(" {}:{}", i + g.len(), text::grapheme_cols(g)) }
        println!();
    }
}
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (r, steps) = (Rng(a[2].parse().unwrap()), a[3].parse().unwrap());
    match a[1].as_str() { "text" => widths(r, steps), "edit" => edits(r, steps), "paint" => paints(r, steps), _ => keys() }
}
