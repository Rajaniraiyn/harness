//! A question in place of the input line: a list to choose from, narrowed
//! by typing.
//!
//! What it asks is the hub's. The input line, with whatever was typed there,
//! comes back when it closes.

use edit::{Action, Editor, Outcome, Rows, Suggestion};
use proto::{Choice, Question};

/// What a key did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Picked {
    /// Nothing, or nothing to act on.
    No,
    Bell,
    /// Repaint.
    Changed,
    /// Asked and not answered.
    Closed,
    /// The answer: what a choice inserts, or other text.
    Chosen(String),
}

#[derive(Debug)]
pub(crate) struct Picker {
    /// The question's number.
    pub(crate) nth: u64,
    pub(crate) question: Question,
    pub(crate) editor: Editor,
}

impl Picker {
    pub(crate) fn new(nth: u64, question: Question) -> Self {
        let mut picker = Self {
            nth,
            question,
            editor: Editor::new(),
        };
        picker.start();
        picker
    }

    /// Show the list from the current choice on.
    fn start(&mut self) {
        self.narrow();
        let Question { choices, now, .. } = &self.question;
        let now = choices.iter().position(|c| c.value == *now);
        for _ in 0..now.unwrap_or(0) {
            self.editor.apply(Action::MoveDown);
        }
    }

    /// The list is another now; what was typed stays.
    pub(crate) fn ask(&mut self, question: Question) {
        self.question = question;
        self.editor.refresh_suggestions();
        if self.editor.text().is_empty() {
            self.start();
        } else {
            self.narrow();
        }
    }

    /// List the choices that contain what is typed.
    fn narrow(&mut self) {
        let Some(key) = self.editor.wants_suggestions() else {
            return;
        };
        let typed = self.editor.text().trim();
        let hits = self.question.choices.iter().filter_map(|c| {
            let at = find(&c.label, typed);
            let marks = at.map_or(0..0, |at| at..at + typed.len());
            (at.is_some() || find(&c.detail, typed).is_some())
                .then(|| suggestion(c.clone()).marks(marks.collect(), Vec::new()))
        });
        let hits = hits.collect();
        // It replaces all that is typed, whatever the cursor.
        self.editor.set_suggestions(key, 0, hits);
    }

    /// Do `action`.
    pub(crate) fn apply(&mut self, action: Action, rows: &mut dyn Rows) -> Picked {
        let action = match action {
            Action::Dismiss | Action::Interrupt | Action::Eof => return Picked::Closed,
            // One line, and no past.
            Action::Newline | Action::HistorySearch => return Picked::No,
            Action::InsertText(text) => Action::InsertText(text.replace(['\r', '\n'], " ")),
            action => action,
        };
        match self.editor.apply_with(action, rows) {
            Outcome::Nothing => Picked::No,
            Outcome::Completed(s) => Picked::Chosen(s.insert),
            // Nothing on the list.
            Outcome::Submit(text) if self.question.free && !text.trim().is_empty() => {
                Picked::Chosen(text.trim().to_owned())
            }
            Outcome::Bell | Outcome::Submit(_) => Picked::Bell,
            _ => {
                self.narrow();
                Picked::Changed
            }
        }
    }
}

/// What the editor makes of `choice`.
pub(crate) fn suggestion(choice: Choice) -> Suggestion {
    let marks = |at: Vec<u64>| at.into_iter().map(|at| at as usize).collect();
    let mut suggestion = Suggestion::labelled(choice.value, choice.label);
    suggestion.token = choice.token;
    suggestion
        .detail(choice.detail)
        .marks(marks(choice.marks), marks(choice.detail_marks))
}

/// Where `typed` is in `text`; ASCII letters match in either case.
fn find(text: &str, typed: &str) -> Option<usize> {
    let (text, typed) = (text.as_bytes(), typed.as_bytes());
    // (Whole characters match whole ones, so it is a boundary.)
    (0..=text.len().checked_sub(typed.len())?)
        .find(|&at| text[at..at + typed.len()].eq_ignore_ascii_case(typed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use edit::BufferRows;

    fn picker(free: bool) -> Picker {
        let choice = |label: &str, detail: &str| Choice::new(label, label).detail(detail);
        let question = Question {
            choices: vec![
                choice("a/one", "First"),
                choice("a/two", "Second"),
                choice("b/three", "Third"),
            ],
            now: "a/two".to_owned(),
            free,
            ..Question::default()
        };
        Picker::new(1, question)
    }

    fn keys(p: &mut Picker, actions: impl IntoIterator<Item = Action>) -> Picked {
        let mut last = Picked::No;
        for action in actions {
            last = p.apply(action, &mut BufferRows::default());
            p.editor.check();
        }
        last
    }

    fn typed(text: &str) -> impl Iterator<Item = Action> {
        text.chars().map(Action::Insert)
    }

    fn chosen(answer: &str) -> Picked {
        Picked::Chosen(answer.into())
    }

    #[test]
    fn enter_takes_the_choice_under_the_cursor() {
        assert_eq!(keys(&mut picker(false), [Action::Accept]), chosen("a/two"));
        let down = [Action::MoveDown, Action::Accept];
        assert_eq!(keys(&mut picker(false), down), chosen("b/three"));
        for close in [Action::Dismiss, Action::Interrupt, Action::Eof] {
            assert_eq!(keys(&mut picker(false), [close]), Picked::Closed);
        }
    }

    #[test]
    fn typing_narrows_by_label_and_detail() {
        let mut p = picker(false);
        keys(&mut p, typed("THI"));
        assert_eq!(p.editor.menu().map(|m| m.items().len()), Some(1));
        assert_eq!(keys(&mut p, [Action::Accept]), chosen("b/three"));
        let mut p = picker(false);
        // Back to nothing typed: all of them again.
        keys(&mut p, typed("x").chain([Action::DeleteLeft]));
        assert_eq!(p.editor.menu().map(|m| m.items().len()), Some(3));
    }

    #[test]
    fn free_text_is_an_answer_where_it_may_be() {
        let other = || typed("c/four").chain([Action::Accept]);
        assert_eq!(keys(&mut picker(false), other()), Picked::Bell);
        let mut p = picker(true);
        assert_eq!(keys(&mut p, other()), chosen("c/four"));
    }

    #[test]
    fn a_list_that_comes_later_keeps_what_was_typed() {
        let mut p = picker(false);
        let question = p.question.clone();
        let mut empty = question.clone();
        empty.choices.clear();
        p.ask(empty);
        keys(&mut p, typed("one"));
        assert!(p.editor.menu().is_none());
        p.ask(question);
        assert_eq!(keys(&mut p, [Action::Accept]), chosen("a/one"));
    }
}
