//! Slash commands: one table, how a line names one, what fits where the
//! cursor is, and what each lets the user choose from. (What they do is the
//! session's.)

use proto::{Choice, Question};

use crate::chat::Change;

/// Which command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Id {
    Help,
    Clear,
    Compact,
    Model,
    Effort,
    Resume,
    Rewind,
    Fork,
    Usage,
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
    spec(
        Id::Compact,
        "compact",
        "[focus]",
        "sum the conversation up, to go on with less",
    ),
    spec(Id::Model, "model", "[id]", "choose the model"),
    spec(Id::Effort, "effort", "[level]", "how hard the model thinks"),
    spec(
        Id::Resume,
        "resume",
        "[name]",
        "go on with another session, or a saved one",
    ),
    spec(
        Id::Rewind,
        "rewind",
        "[number]",
        "go back to before a message (files stay as they are)",
    ),
    spec(
        Id::Fork,
        "fork",
        "",
        "go on in a new session, and leave this one as it is",
    ),
    spec(Id::Usage, "usage", "", "tokens used by this conversation"),
    spec(Id::Exit, "exit", "", "leave (also /quit, Ctrl+D)"),
];

/// Asks for the model's own effort.
pub(crate) const DEFAULT: &str = "default";

/// The name of an effort.
pub(crate) fn level(effort: Option<&str>) -> &str {
    effort.unwrap_or(DEFAULT)
}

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

/// The commands there are, and what they do.
pub(crate) fn help() -> Vec<Choice> {
    let about = |c: &Spec| {
        let name = format!("/{} {}", c.name, c.args);
        Choice::new(format!("/{}", c.name), name.trim_end()).detail(c.help)
    };
    COMMANDS.iter().map(about).collect()
}

/// What the command is called.
fn name(id: Id) -> &'static str {
    let spec = COMMANDS.iter().find(|c| c.id == id);
    spec.map_or("", |c| c.name)
}

/// What a question is about, for whoever hears the answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum About {
    /// It is the argument of this command.
    Command(Id),
    /// Whether to do this.
    Sure(Change),
}

/// What to ask to complete command `id`. `now` is what is set.
pub(crate) fn question(id: Id, choices: Vec<Choice>, now: &str, more: bool) -> Question {
    let none = choices.is_empty();
    let or = |nothing, hint| if none { nothing } else { hint };
    let (prompt, hint) = match id {
        Id::Model if more => ("model: ", "asking which there are\u{2026} (or type one)"),
        Id::Model => ("model: ", or("type one", "type to search")),
        Id::Effort => ("effort: ", "how hard the model thinks"),
        Id::Resume => ("session: ", or("there is no other", "type to search")),
        Id::Rewind => (
            "back to before: ",
            or("nothing was said yet", "type to search"),
        ),
        _ => ("a reply is under way: ", ""),
    };
    Question {
        about: name(id).to_owned(),
        prompt: prompt.to_owned(),
        hint: hint.to_owned(),
        choices,
        now: now.to_owned(),
        free: matches!(id, Id::Model | Id::Effort),
        more,
    }
}

/// How to leave, when a reply is under way.
pub(crate) const STOP: &str = "stop";
pub(crate) const BACKGROUND: &str = "background";

pub(crate) fn exits() -> Vec<Choice> {
    vec![
        Choice::new(BACKGROUND, "keep it running in the background")
            .detail("/resume gets back to it"),
        Choice::new(STOP, "stop it and quit"),
    ]
}

/// Answers to [`sure`].
pub(crate) const YES: &str = "yes";
pub(crate) const COMPACT: &str = "compact";

/// Whether to do that although it makes the prompt cache useless.
pub(crate) fn sure(to: &Change, cached: u64, cost: Option<u64>, now: &proto::Model) -> Question {
    let (prompt, yes, no) = match to {
        Change::Effort(to) => (
            "this may break the prompt cache: ",
            format!("set effort to {}", level(to.as_deref())),
            level(now.effort.as_deref()),
        ),
        Change::Model(name) => (
            "this breaks the prompt cache: ",
            format!("switch to {name}"),
            now.name.as_deref().unwrap_or_default(),
        ),
    };
    Question {
        about: proto::SURE.to_owned(),
        prompt: prompt.to_owned(),
        choices: vec![
            Choice::new(YES, yes).detail(proto::words::again(cached, cost)),
            Choice::new(COMPACT, "compact first").detail("then it reads only a summary"),
            Choice::new("", format!("keep {no}")),
        ],
        now: YES.to_owned(),
        ..Question::default()
    }
}

/// The line that asks for that.
pub(crate) fn change_line(to: &Change) -> String {
    match to {
        Change::Model(to) => format!("/{} {to}", name(Id::Model)),
        Change::Effort(to) => format!("/{} {}", name(Id::Effort), level(to.as_deref())),
    }
}

/// The efforts to choose from, for a model that takes `efforts`.
pub(crate) fn levels(efforts: Vec<String>, now: Option<&str>) -> Vec<Choice> {
    let own = (!efforts.is_empty()).then(|| DEFAULT.to_owned());
    let about = |l: String| {
        let about = if l == level(now) { "now" } else { "" };
        Choice::new(&*l, &*l).detail(about)
    };
    own.into_iter().chain(efforts).map(about).collect()
}

/// The messages to go back to, the last first.
pub(crate) fn turns<'a>(turns: impl Iterator<Item = &'a str>) -> Vec<Choice> {
    let turns = turns.enumerate();
    let turns = turns.map(|(i, text)| Choice::new((i + 1).to_string(), text));
    let mut turns: Vec<_> = turns.collect();
    turns.reverse();
    turns
}

/// How long ago that was.
pub(crate) fn ago(seconds: u64) -> String {
    let units = [(86_400, "day"), (3_600, "hour"), (60, "minute")];
    let unit = units.iter().find(|(size, _)| seconds >= *size);
    unit.map_or_else(
        || "just now".to_owned(),
        |(size, name)| {
            let n = seconds / size;
            format!("{n} {name}{} ago", if n == 1 { "" } else { "s" })
        },
    )
}

/// Values suggested at most.
const MAX_VALUES: usize = 50;

/// While the cursor, before which is `text`, is in a `/word` at the very start
/// of the input: commands whose name starts with what is typed. None once the
/// word is exactly a command and the only match (Enter then submits it).
///
/// After a command that takes an argument, those of its `values` that
/// contain what is typed.
///
/// Also where in `text` that goes.
pub(crate) fn suggest(
    text: &str,
    values: impl FnOnce(Id) -> Vec<Choice>,
) -> Option<(usize, Vec<Choice>)> {
    let (word, _) = split(text)?;
    // Behind the slash, the word and the space.
    let at = word.len() + 2;
    if let Some(typed) = text.get(at..) {
        let command = COMMANDS.iter().find(|c| c.name == word)?;
        if command.args.is_empty() {
            return None;
        }
        let hit = |c: Choice| {
            let at = c.label.find(typed)?;
            let marks = (at as u64..(at + typed.len()) as u64).collect();
            Some(Choice { marks, ..c })
        };
        let hits = values(command.id).into_iter().filter_map(hit);
        let hits: Vec<Choice> = hits.take(MAX_VALUES).collect();
        // Typed in full: Enter submits it.
        let done = hits.iter().any(|h| {
            h.label == typed || h.label.split_once('/').is_some_and(|(_, id)| id == typed)
        });
        return (!done && !hits.is_empty()).then_some((at, hits));
    }
    let hits = COMMANDS.iter().filter(|c| c.name.starts_with(word));
    let hits: Vec<&Spec> = hits.collect();
    if let [only] = hits.as_slice()
        && only.name == word
    {
        return None;
    }
    let choice = |c: &Spec| {
        let (space, gap) = if c.args.is_empty() {
            ("", "")
        } else {
            (" ", "  ")
        };
        Choice {
            marks: (1..=word.len() as u64).collect(),
            ..Choice::new(format!("/{}{space}", c.name), format!("/{}", c.name))
                .detail(format!("{}{gap}{}", c.args, c.help))
        }
    };
    Some((0, hits.into_iter().map(choice).collect()))
}

#[cfg(test)]
mod tests {
    macro_rules! known {
        ($id:expr, $arg:expr) => {
            Some(Command::Known($id, $arg))
        };
    }
    use super::{Choice, Command, Id, parse, suggest};

    /// Parsing and suggestions are total; what is suggested replaces from the
    /// line start and is a command.
    #[test]
    fn commands() {
        bolero::check!().with_type::<String>().for_each(|text| {
            let _ = parse(text.trim());
            if let Some((start, choices)) = suggest(text, |_| Vec::new()) {
                assert_eq!(start, 0);
                assert!(choices.iter().all(|c| c.value.starts_with('/')));
            }
        });
    }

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
        let names = |t: &str| {
            suggest(t, |_| Vec::new())
                .map(|(s, v)| (s, v.into_iter().map(|i| i.label).collect::<Vec<_>>()))
        };
        assert_eq!(
            names("/"),
            Some((
                0,
                vec![
                    "/help".into(),
                    "/clear".into(),
                    "/compact".into(),
                    "/model".into(),
                    "/effort".into(),
                    "/resume".into(),
                    "/rewind".into(),
                    "/fork".into(),
                    "/usage".into(),
                    "/exit".into()
                ]
            ))
        );
        assert_eq!(names("/m"), Some((0, vec!["/model".into()])));
        assert_eq!(names("/exit"), None, "exactly a command: Enter submits");
        assert_eq!(names("/model x"), None, "nothing on offer");
        assert_eq!(names("a /m"), None, "not at the start");
        assert_eq!(names("/x"), Some((0, vec![])));
        let values = |id| match id {
            Id::Model => ["a/m-1", "a/m-12"].map(|m| Choice::new(m, m)).into(),
            _ => ["high", "xhigh"].map(|e| Choice::new(e, e)).into(),
        };
        let ids = |t: &str| {
            let (at, items) = suggest(t, values)?;
            Some((at, items.into_iter().map(|i| i.value).collect::<Vec<_>>()))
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
