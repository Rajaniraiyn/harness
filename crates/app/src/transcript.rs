//! Streaming text → whole transcript lines.
//!
//! The painter prints whole lines above the prompt; a reply arrives in
//! arbitrary pieces. Text is held until a line break, or until it no longer
//! fits one row (then it is cut at the last space that fits, or hard at the
//! width), and the unfinished tail is shown live in the prompt's footer.

use paint::{Line, Style};

/// The reply being streamed.
#[derive(Clone, Debug, Default)]
pub(crate) struct Stream {
    tail: String,
    /// A wrap just happened: spaces that would start the next row are dropped.
    skip: bool,
}

impl Stream {
    /// The unfinished line.
    pub(crate) fn tail(&self) -> &str {
        &self.tail
    }

    /// Append `text`; finished lines (each at most `width` columns) go to `out`.
    pub(crate) fn push(&mut self, text: &str, width: usize, style: Style, out: &mut Vec<Line>) {
        let width = width.max(1);
        let mut pieces = text.split('\n').peekable();
        while let Some(piece) = pieces.next() {
            for c in piece.chars().filter(|&c| c != '\r') {
                if self.skip && c == ' ' {
                    continue;
                }
                self.skip = false;
                self.tail.push(c);
            }
            self.wrap(width, style, out);
            if pieces.peek().is_some() {
                self.skip = false;
                out.push(Line::styled(std::mem::take(&mut self.tail), style));
            }
        }
    }

    fn wrap(&mut self, width: usize, style: Style, out: &mut Vec<Line>) {
        while text::cols(&self.tail) > width {
            let fit = text::col_to_offset(&self.tail, width);
            let cut = match self.tail[..fit].rfind(' ') {
                Some(i) if i > 0 => i + 1,
                _ if fit > 0 => fit,
                // A cluster wider than the row: it goes on a row of its own.
                _ => text::next_boundary(&self.tail, 0).max(1),
            };
            let rest = self.tail.split_off(cut);
            let rest = rest.trim_start_matches(' ');
            self.skip = rest.is_empty();
            let line = std::mem::replace(&mut self.tail, rest.to_owned());
            out.push(Line::styled(line.trim_end_matches(' '), style));
        }
    }

    /// The reply ended: the unfinished line, if any, goes to `out`.
    pub(crate) fn flush(&mut self, style: Style, out: &mut Vec<Line>) {
        self.skip = false;
        if !self.tail.is_empty() {
            out.push(Line::styled(std::mem::take(&mut self.tail), style));
        }
    }
}

#[cfg(any(test, kani))]
pub(crate) fn line_text(l: &Line) -> String {
    l.spans.iter().map(|s| s.text.as_str()).collect()
}

#[cfg(test)]
mod tests {
    use super::{Stream, line_text};
    use paint::Style;

    fn run(pieces: &[&str], width: usize) -> (Vec<String>, String) {
        let mut s = Stream::default();
        let mut out = Vec::new();
        for p in pieces {
            s.push(p, width, Style::PLAIN, &mut out);
        }
        (out.iter().map(line_text).collect(), s.tail().to_owned())
    }

    #[test]
    fn lines_break_and_wrap() {
        assert_eq!(
            run(&["he", "llo\nwor", "ld"], 80),
            (vec!["hello".into()], "world".into())
        );
        assert_eq!(
            run(&["a\n\nb\n"], 80),
            (vec!["a".into(), String::new(), "b".into()], String::new())
        );
        assert_eq!(
            run(&["the quick brown fox"], 10),
            (vec!["the quick".into()], "brown fox".into())
        );
        assert_eq!(
            run(&["abcdefghijkl"], 5),
            (vec!["abcde".into(), "fghij".into()], "kl".into())
        );
        assert_eq!(
            run(&["\u{4e16}\u{754c}"], 1),
            (vec!["\u{4e16}".into(), "\u{754c}".into()], String::new())
        );
    }
}
