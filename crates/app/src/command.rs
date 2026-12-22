//! Slash commands: one table, how a line names one, the `/` menu, and what
//! each does to the conversation. The front ends print, and do what
//! [`Then`] leaves to them.

use edit::Suggestion;
use paint::{Span, Style};

use crate::chat::Chat;
use crate::transcript::{DIM, Print};

/// Which command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Id {
    Help,
    Clear,
    Model,
    Effort,
    Exit,
}

/// A command the menu offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Spec {
    id: Id,
    /// Without the slash.
    name: &'static str,
    /// Argument synopsis (empty: none).
    args: &'static str,
    /// One line of help.
    help: &'static str,
}

const fn spec(id: Id, name: &'static str, args: &'static str, help: &'static str) -> Spec {
    Spec {
        id,
        name,
        args,
        help,
    }
}

/// Every command, in menu order.
const COMMANDS: &[Spec] = &[
    spec(Id::Help, "help", "", "show commands and keys"),
    spec(
        Id::Clear,
        "clear",
        "",
        "clear the screen and the conversation",
    ),
    spec(Id::Model, "model", "[id]", "list the models, or switch"),
    spec(Id::Effort, "effort", "[level]", "how hard the model thinks"),
    spec(Id::Exit, "exit", "", "leave (also /quit, Ctrl+D)"),
];

/// Asks for the model's own effort.
const DEFAULT: &str = "default";

/// A parsed command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Command<'a> {
    /// This one, with this argument.
    Known(Id, Option<&'a str>),
    /// `/<word>` that is no command.
    Unknown(&'a str),
}

/// The command `line` (already trimmed) names; `None` for a chat message.
/// Only `/` followed by letters is a command word, so a message starting
/// with a path (`/usr/bin …`) is still a message.
pub(crate) fn parse(line: &str) -> Option<Command<'_>> {
    if matches!(line, "exit" | "quit" | ":q" | "/quit") {
        return Some(Command::Known(Id::Exit, None));
    }
    let (word, arg) = split(line)?;
    if word.is_empty() || !word.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let arg = Some(arg.trim()).filter(|a| !a.is_empty());
    Some(match COMMANDS.iter().find(|c| c.name == word) {
        Some(c) => Command::Known(c.id, arg),
        None => Command::Unknown(word),
    })
}

/// `/word` and, after one space, the rest.
fn split(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix('/')?;
    Some(rest.split_once(char::is_whitespace).unwrap_or((rest, "")))
}

/// What is left for the front end to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Then {
    Nothing,
    /// Say what went wrong.
    Failed(String),
    /// Say what the keys do, where there are any.
    Keys,
    /// Print the [`models`] once they are known.
    Models,
    /// Start with an empty screen.
    Clear,
    Exit,
}

/// Do what `command` says.
pub(crate) fn run(command: &Command<'_>, chat: &mut Chat, print: Print<'_>) -> Then {
    let (id, arg) = match *command {
        Command::Known(id, arg) => (id, arg),
        Command::Unknown(word) => {
            return Then::Failed(format!("unknown command /{word} (try /help)"));
        }
    };
    match (id, arg) {
        (Id::Help, _) => {
            for c in COMMANDS {
                let name = format!("  {:<16}", format!("/{} {}", c.name, c.args));
                print(&[
                    Span::new(&name, Style::PLAIN.bold()),
                    Span::new(c.help, DIM),
                ]);
            }
            return Then::Keys;
        }
        (Id::Clear, _) => {
            chat.clear();
            return Then::Clear;
        }
        (Id::Model, None) => {
            print(&[Span::new(&format!("model: {}", chat.model()), DIM)]);
            if chat.models.offers().next().is_none() {
                chat.discover();
                return Then::Models;
            }
            models(chat, print);
        }
        (Id::Model, Some(name)) => {
            if !chat.select(name) {
                return Then::Failed("no provider: set an API key first".to_owned());
            }
            print(&[Span::new(&format!("model: {}", chat.model()), DIM)]);
        }
        (Id::Effort, None) => {
            let (levels, set) = chat.efforts();
            let or = match levels {
                [] => String::new(),
                _ => format!(" (of {DEFAULT}, {})", levels.join(", ")),
            };
            let line = format!("effort: {}{or}", set.unwrap_or(DEFAULT));
            print(&[Span::new(&line, DIM)]);
        }
        // What a model takes is for its server to say: names tell only so
        // much.
        (Id::Effort, Some(level)) => {
            if !chat.set_effort(Some(level).filter(|&l| l != DEFAULT)) {
                return Then::Failed(chat.model());
            }
            print(&[Span::new(&format!("model: {}", chat.model()), DIM)]);
        }
        (Id::Exit, _) => return Then::Exit,
    }
    Then::Nothing
}

/// Print the models on offer.
pub(crate) fn models(chat: &Chat, print: Print<'_>) {
    for (id, name) in chat.models.offers() {
        let name = format!("  {name}");
        let name = if name.len() > 2 { &*name } else { "" };
        print(&[Span::plain("  "), Span::plain(&id), Span::new(name, DIM)]);
    }
}

/// What can follow a command, and what to say about each.
pub(crate) fn values(id: Id, chat: &mut Chat) -> Vec<(String, String)> {
    match id {
        Id::Model => {
            chat.discover();
            let offers = chat.models.offers();
            offers.map(|(id, name)| (id, name.to_owned())).collect()
        }
        Id::Effort => {
            let (levels, set) = chat.efforts();
            let own = (!levels.is_empty()).then_some(&DEFAULT);
            let all = own.into_iter().chain(levels);
            all.map(|&level| {
                let about = if level == set.unwrap_or(DEFAULT) {
                    "now"
                } else {
                    ""
                };
                (level.to_owned(), about.to_owned())
            })
            .collect()
        }
        _ => Vec::new(),
    }
}

/// Values suggested at most.
const MAX_VALUES: usize = 50;

/// Menu items while the cursor is in a `/word` at the very start of the
/// input: commands whose name starts with what is typed. None once the word
/// is exactly a command and the only match (Enter then submits it).
///
/// After a command that takes an argument, those of its `values` that
/// contain what is typed.
pub(crate) fn suggest(
    text: &str,
    cursor: usize,
    values: impl FnOnce(Id) -> Vec<(String, String)>,
) -> Option<(usize, Vec<Suggestion>)> {
    let (word, _) = split(text)?;
    // Behind the slash, the word and the space.
    let at = word.len() + 2;
    if let Some(typed) = text.get(at..cursor) {
        let command = COMMANDS.iter().find(|c| c.name == word)?;
        if command.args.is_empty() {
            return None;
        }
        let hits: Vec<Suggestion> = values(command.id)
            .into_iter()
            .filter_map(|(value, about)| {
                let hit = value.find(typed)?;
                Some(
                    Suggestion::labelled(value.clone(), value)
                        .detail(about)
                        .marks((hit..hit + typed.len()).collect(), Vec::new()),
                )
            })
            .take(MAX_VALUES)
            .collect();
        // Typed in full: Enter submits it.
        let done = hits.iter().any(|h| {
            h.label == typed || h.label.split_once('/').is_some_and(|(_, id)| id == typed)
        });
        return (!done && !hits.is_empty()).then_some((at, hits));
    }
    let typed = text.get(..cursor)?.strip_prefix('/')?;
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
            let (space, gap) = if c.args.is_empty() {
                ("", "")
            } else {
                (" ", "  ")
            };
            Suggestion::labelled(format!("/{}{space}", c.name), format!("/{}", c.name))
                .detail(format!("{}{gap}{}", c.args, c.help))
                .marks((1..=typed.len()).collect(), Vec::new())
        })
        .collect();
    Some((0, items))
}

#[cfg(test)]
mod tests {
    macro_rules! known {
        ($id:expr, $arg:expr) => {
            Some(Command::Known($id, $arg))
        };
    }
    use super::{Command, Id, parse, suggest};

    #[test]
    fn commands_parse() {
        assert_eq!(parse("/help"), known!(Id::Help, None));
        assert_eq!(parse("/model  gpt-x "), known!(Id::Model, Some("gpt-x")));
        assert_eq!(parse("/model"), known!(Id::Model, None));
        assert_eq!(parse("/quit"), known!(Id::Exit, None));
        assert_eq!(parse(":q"), known!(Id::Exit, None));
        assert_eq!(parse("/nope x"), Some(Command::Unknown("nope")));
        assert_eq!(parse("/usr/bin is a path"), None);
        assert_eq!(parse("/"), None);
        assert_eq!(parse("hello /help"), None);
        assert_eq!(parse("exit now"), None);
    }

    #[test]
    fn menu_at_line_start() {
        let names = |t: &str, c: usize| {
            suggest(t, c, |_| Vec::new())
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
                    "/effort".into(),
                    "/exit".into()
                ]
            ))
        );
        assert_eq!(names("/m", 2), Some((0, vec!["/model".into()])));
        assert_eq!(names("/exit", 5), None, "exactly a command: Enter submits");
        assert_eq!(names("/model x", 8), None, "nothing on offer");
        assert_eq!(names("a /m", 4), None, "not at the start");
        assert_eq!(names("/x", 2), Some((0, vec![])));
        let values = |id| match id {
            Id::Model => ["a/m-1", "a/m-12"]
                .map(|v| (v.to_owned(), String::new()))
                .into(),
            _ => ["high", "xhigh"]
                .map(|v| (v.to_owned(), String::new()))
                .into(),
        };
        let ids = |t: &str| {
            let (at, items) = suggest(t, t.len(), values)?;
            Some((at, items.into_iter().map(|i| i.insert).collect::<Vec<_>>()))
        };
        assert_eq!(
            ids("/model 1"),
            Some((7, vec!["a/m-1".into(), "a/m-12".into()]))
        );
        assert_eq!(ids("/model a/m-12"), None, "in full: Enter submits");
        assert_eq!(ids("/model a/m-1"), None);
        assert_eq!(ids("/model z"), None);
        assert_eq!(
            ids("/effort hi"),
            Some((8, vec!["high".into(), "xhigh".into()]))
        );
        assert_eq!(ids("/effort high"), None);
        assert_eq!(ids("/help h"), None, "takes nothing");
        assert_eq!(ids("/nope h"), None);
    }
}
