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
        args: "<name>",
        help: "show or switch the model",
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

/// Menu items while the cursor is in a `/word` at the very start of the
/// input: commands whose name starts with what is typed. None once the word
/// is exactly a command and the only match (Enter then submits it).
pub(crate) fn suggest(text: &str, cursor: usize) -> Option<(usize, Vec<Suggestion>)> {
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
            suggest(t, c).map(|(s, v)| (s, v.into_iter().map(|i| i.label).collect::<Vec<_>>()))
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
        assert_eq!(names("/model x", 8), None, "past the word");
        assert_eq!(names("a /m", 4), None, "not at the start");
        assert_eq!(names("/x", 2), Some((0, vec![])));
    }
}
