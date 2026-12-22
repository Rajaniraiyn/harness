//! A question in place of the input line: a list to choose from, narrowed
//! by typing.
//!
//! A picker is data. Each [`Choice`] carries the command line that choosing
//! it runs, so a new one needs a list and nothing else. The input line, with
//! whatever was typed there, comes back when it closes.

use edit::{Action, Editor, Outcome, Rows, Suggestion};

use crate::command::Id;

/// One answer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Choice {
    pub(crate) label: String,
    pub(crate) detail: String,
    /// The command line it stands for.
    pub(crate) run: String,
}

/// What to ask.
#[derive(Clone, Debug)]
pub(crate) struct Question {
    /// The command it completes.
    pub(crate) id: Id,
    pub(crate) prompt: &'static str,
    /// Shown while nothing is typed.
    pub(crate) hint: &'static str,
    pub(crate) choices: Vec<Choice>,
    /// The choice to start on.
    pub(crate) now: usize,
    /// Text that matches nothing is an answer too: to this command.
    pub(crate) free: Option<&'static str>,
}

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
    /// Run this line.
    Run(String),
}

#[derive(Debug)]
pub(crate) struct Picker {
    question: Question,
    editor: Editor,
}

impl Picker {
    pub(crate) fn new(question: Question) -> Self {
        let mut picker = Self {
            question,
            editor: Editor::new(),
        };
        picker.start();
        picker
    }

    /// Show the list from the current choice on.
    fn start(&mut self) {
        self.narrow();
        for _ in 0..self.question.now {
            self.editor.apply(Action::MoveDown);
        }
    }

    pub(crate) fn id(&self) -> Id {
        self.question.id
    }

    pub(crate) fn prompt(&self) -> &'static str {
        self.question.prompt
    }

    pub(crate) fn hint(&self) -> &'static str {
        self.question.hint
    }

    pub(crate) fn editor(&self) -> &Editor {
        &self.editor
    }

    pub(crate) fn editor_mut(&mut self) -> &mut Editor {
        &mut self.editor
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
        let all = self.question.choices.iter().enumerate();
        let hits = all.filter_map(|(i, c)| {
            let at = find(&c.label, typed);
            if at.is_none() && find(&c.detail, typed).is_none() {
                return None;
            }
            let marks = at.map_or_else(Vec::new, |at| (at..at + typed.len()).collect());
            Some(
                Suggestion::labelled(i.to_string(), &*c.label)
                    .detail(&*c.detail)
                    .marks(marks, Vec::new()),
            )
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
            Outcome::Bell => Picked::Bell,
            Outcome::Completed(s) => {
                let chosen = s.insert.parse().ok();
                let chosen = chosen.and_then(|i: usize| self.question.choices.get(i));
                chosen.map_or(Picked::Closed, |c| Picked::Run(c.run.clone()))
            }
            // Nothing on the list.
            Outcome::Submit(text) => match self.question.free {
                Some(command) if !text.trim().is_empty() => {
                    Picked::Run(format!("{command} {}", text.trim()))
                }
                _ => Picked::Bell,
            },
            _ => {
                self.narrow();
                Picked::Changed
            }
        }
    }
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

    fn picker(free: Option<&'static str>) -> Picker {
        let choice = |label: &str, detail: &str| Choice {
            label: label.into(),
            detail: detail.into(),
            run: format!("/model {label}"),
        };
        Picker::new(Question {
            id: Id::Model,
            prompt: "model: ",
            hint: "",
            choices: vec![
                choice("a/one", "First"),
                choice("a/two", "Second"),
                choice("b/three", "Third"),
            ],
            now: 1,
            free,
        })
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

    fn run(line: &str) -> Picked {
        Picked::Run(line.into())
    }

    #[test]
    fn enter_takes_the_choice_under_the_cursor() {
        assert_eq!(
            keys(&mut picker(None), [Action::Accept]),
            run("/model a/two")
        );
        let down = [Action::MoveDown, Action::Accept];
        assert_eq!(keys(&mut picker(None), down), run("/model b/three"));
        for close in [Action::Dismiss, Action::Interrupt, Action::Eof] {
            assert_eq!(keys(&mut picker(None), [close]), Picked::Closed);
        }
    }

    #[test]
    fn typing_narrows_by_label_and_detail() {
        let mut p = picker(None);
        keys(&mut p, typed("THI"));
        assert_eq!(p.editor.menu().map(|m| m.items().len()), Some(1));
        assert_eq!(keys(&mut p, [Action::Accept]), run("/model b/three"));
        let mut p = picker(None);
        // Back to nothing typed: all of them again.
        keys(&mut p, typed("x").chain([Action::DeleteLeft]));
        assert_eq!(p.editor.menu().map(|m| m.items().len()), Some(3));
    }

    #[test]
    fn free_text_is_an_answer_where_it_may_be() {
        let other = || typed("c/four").chain([Action::Accept]);
        assert_eq!(keys(&mut picker(None), other()), Picked::Bell);
        let mut p = picker(Some("/model"));
        assert_eq!(keys(&mut p, other()), run("/model c/four"));
    }

    #[test]
    fn a_list_that_comes_later_keeps_what_was_typed() {
        let mut p = picker(None);
        let question = p.question.clone();
        let mut empty = question.clone();
        empty.choices.clear();
        p.ask(empty);
        keys(&mut p, typed("one"));
        assert!(p.editor.menu().is_none());
        p.ask(question);
        assert_eq!(keys(&mut p, [Action::Accept]), run("/model a/one"));
    }
}
