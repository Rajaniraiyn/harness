//! Slash commands: parsing a submitted line and the `/` menu at line start.

use edit::Suggestion;

/// A command the menu offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Spec {
    /// Without the slash.
    pub(crate) name: &'static str,
    /// Argument synopsis (empty: none).
    pub(crate) args: &'static str,
    /// One line of help.
    pub(crate) help: &'static str,
}

impl Spec {
    /// `/name <args>`.
    pub(crate) fn usage(&self) -> String {
        let gap = if self.args.is_empty() { "" } else { " " };
        format!("/{}{gap}{}", self.name, self.args)
    }
}

/// Every command, in menu order.
pub(crate) const COMMANDS: &[Spec] = &[
    Spec {
        name: "help",
        args: "",
        help: "show commands and keys",
    },
    Spec {
        name: "clear",
        args: "",
        help: "clear the screen and the conversation",
    },
    Spec {
        name: "model",
        args: "[id]",
        help: "list the models, or switch",
    },
    Spec {
        name: "exit",
        args: "",
        help: "leave (also /quit, Ctrl+D)",
    },
];

/// A parsed command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Command<'a> {
    /// `/help`.
    Help,
    /// `/clear`.
    Clear,
    /// `/model [name]`.
    Model(Option<&'a str>),
    /// `/exit`, `/quit`, `exit`, `quit`, `:q`.
    Exit,
    /// `/<word>` that is no command.
    Unknown(&'a str),
}

/// The command `line` (already trimmed) names; `None` for a chat message.
/// Only `/` followed by letters is a command word, so a message starting
/// with a path (`/usr/bin …`) is still a message.
pub(crate) fn parse(line: &str) -> Option<Command<'_>> {
    if matches!(line, "exit" | "quit" | ":q") {
        return Some(Command::Exit);
    }
    let rest = line.strip_prefix('/')?;
    let (word, arg) = match rest.find(char::is_whitespace) {
        Some(i) => (&rest[..i], rest[i..].trim()),
        None => (rest, ""),
    };
    if word.is_empty() || !word.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let arg = (!arg.is_empty()).then_some(arg);
    Some(match word {
        "help" => Command::Help,
        "clear" => Command::Clear,
        "model" => Command::Model(arg),
        "exit" | "quit" => Command::Exit,
        other => Command::Unknown(other),
    })
}

const MODEL: &str = "/model ";
/// Suggestions at most.
const MAX_MODELS: usize = 50;

/// Whether `text` is about to name a model.
pub(crate) fn names_model(text: &str) -> bool {
    text.starts_with(MODEL)
}

/// Menu items while the cursor is in a `/word` at the very start of the
/// input: commands whose name starts with what is typed. None once the word
/// is exactly a command and the only match (Enter then submits it).
///
/// After `/model `, the `models` on offer (id and name) that contain it.
pub(crate) fn suggest<'a>(
    text: &str,
    cursor: usize,
    models: impl Iterator<Item = (String, &'a str)>,
) -> Option<(usize, Vec<Suggestion>)> {
    if names_model(text) {
        let typed = text.get(MODEL.len()..cursor)?;
        let hits: Vec<Suggestion> = models
            .filter_map(|(id, name)| {
                let at = id.find(typed)?;
                Some(
                    Suggestion::new(id.clone())
                        .label(id)
                        .detail(name)
                        .marks((at..at + typed.len()).collect(), Vec::new()),
                )
            })
            .take(MAX_MODELS)
            .collect();
        // Typed in full: Enter submits it.
        let done = hits.iter().any(|h| {
            h.label == typed || h.label.split_once('/').is_some_and(|(_, id)| id == typed)
        });
        return (!done && !hits.is_empty()).then_some((MODEL.len(), hits));
    }
    let typed = text.get(..cursor)?.strip_prefix('/')?;
    if typed.contains(char::is_whitespace) || !text.starts_with('/') {
        return None;
    }
    let hits: Vec<&Spec> = COMMANDS
        .iter()
        .filter(|c| c.name.starts_with(typed))
        .collect();
    if let [only] = hits.as_slice()
        && only.name == typed
    {
        return None;
    }
    let items = hits
        .into_iter()
        .map(|c| {
            let insert = if c.args.is_empty() {
                format!("/{}", c.name)
            } else {
                format!("/{} ", c.name)
            };
            let detail = if c.args.is_empty() {
                c.help.to_owned()
            } else {
                format!("{}  {}", c.args, c.help)
            };
            Suggestion::new(insert)
                .label(format!("/{}", c.name))
                .detail(detail)
                .marks((1..=typed.len()).collect(), Vec::new())
        })
        .collect();
    Some((0, items))
}

#[cfg(test)]
mod tests {
    use super::{Command, parse, suggest};

    #[test]
    fn commands_parse() {
        assert_eq!(parse("/help"), Some(Command::Help));
        assert_eq!(parse("/model  gpt-x "), Some(Command::Model(Some("gpt-x"))));
        assert_eq!(parse("/model"), Some(Command::Model(None)));
        assert_eq!(parse("/quit"), Some(Command::Exit));
        assert_eq!(parse(":q"), Some(Command::Exit));
        assert_eq!(parse("/nope x"), Some(Command::Unknown("nope")));
        assert_eq!(parse("/usr/bin is a path"), None);
        assert_eq!(parse("/"), None);
        assert_eq!(parse("hello /help"), None);
        assert_eq!(parse("exit now"), None);
    }

    #[test]
    fn menu_at_line_start() {
        let names = |t: &str, c: usize| {
            suggest(t, c, std::iter::empty())
                .map(|(s, v)| (s, v.into_iter().map(|i| i.label).collect::<Vec<_>>()))
        };
        assert_eq!(
            names("/", 1),
            Some((
                0,
                vec![
                    "/help".into(),
                    "/clear".into(),
                    "/model".into(),
                    "/exit".into()
                ]
            ))
        );
        assert_eq!(names("/m", 2), Some((0, vec!["/model".into()])));
        assert_eq!(names("/exit", 5), None, "exactly a command: Enter submits");
        assert_eq!(names("/model x", 8), None, "nothing on offer");
        assert_eq!(names("a /m", 4), None, "not at the start");
        assert_eq!(names("/x", 2), Some((0, vec![])));
        let models = || [("a/m-1".to_owned(), "M 1"), ("a/m-12".to_owned(), "")].into_iter();
        let ids = |t: &str| {
            let (at, items) = suggest(t, t.len(), models())?;
            Some((at, items.into_iter().map(|i| i.insert).collect::<Vec<_>>()))
        };
        assert_eq!(
            ids("/model 1"),
            Some((7, vec!["a/m-1".into(), "a/m-12".into()]))
        );
        assert_eq!(ids("/model a/m-12"), None, "in full: Enter submits");
        assert_eq!(ids("/model a/m-1"), None);
        assert_eq!(ids("/model z"), None);
    }
}
