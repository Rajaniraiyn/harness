//! Slash commands: one table, how a line names one, the `/` menu, what each
//! asks of the hub and what it lets the user choose from. The front ends
//! print, and do what [`Then`] leaves to them.

use edit::Suggestion;
use paint::{Span, Style};
use proto::{Ask, Change, Info, Model};

use crate::core::{Core, title};
use crate::picker::{About, Question, hit};
use crate::transcript::{DIM, Print, again};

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
const DEFAULT: &str = "default";

/// The name of an effort.
fn level(effort: Option<&str>) -> &str {
    effort.unwrap_or(DEFAULT)
}

/// The effort it is set to.
fn effort(model: &Model) -> &str {
    level(model.effort.as_deref())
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

/// What is left for the front end to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Then {
    /// Say what went wrong.
    Failed(String),
    /// Say what the keys do, where there are any.
    Keys,
    /// Wait for the hub's answer. ([`Tell::Answer`](proto::Tell::Answer)
    /// without an error is one about the model.)
    Wait,
    /// Let the user choose; or say what there is.
    Pick(Id),
    Exit(Exit),
}

/// How to leave.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Exit {
    /// Ask, if a reply is under way.
    Ask,
    Stop,
    /// The session goes on without us.
    Background,
}

/// Do what `command` says.
pub(crate) fn run(command: &Command<'_>, core: &mut Core, print: Print<'_>) -> Then {
    let (id, arg) = match *command {
        Command::Known(id, arg) => (id, arg),
        Command::Unknown(word) => {
            return Then::Failed(format!("unknown command /{word} (try /help)"));
        }
    };
    match (id, arg) {
        (Id::Help, _) => {
            for c in COMMANDS {
                let name = format!("  {:<18}", format!("/{} {}", c.name, c.args));
                print(&[
                    Span::new(&name, Style::PLAIN.bold()),
                    Span::new(c.help, DIM),
                ]);
            }
            Then::Keys
        }
        (Id::Clear, _) => {
            core.request(&Ask::Clear);
            Then::Wait
        }
        (Id::Compact, focus) => {
            core.request(&Ask::Compact {
                focus: focus.map(str::to_owned),
            });
            Then::Wait
        }
        (Id::Model, None) => {
            core.discover();
            Then::Pick(id)
        }
        (Id::Effort, None) => Then::Pick(id),
        (Id::Resume, None) => {
            core.ask(&Ask::Sessions);
            Then::Pick(id)
        }
        (Id::Rewind, None) => {
            core.ask(&Ask::Turns);
            Then::Pick(id)
        }
        (Id::Rewind, Some(number)) => match number.parse::<u64>() {
            Ok(number @ 1..) => {
                core.request(&Ask::Rewind { to: number - 1 });
                Then::Wait
            }
            _ => Then::Failed(format!("no message {number}")),
        },
        (Id::Fork, _) => {
            core.request(&Ask::Fork);
            Then::Wait
        }
        (Id::Model, Some(name)) => change(core, Change::Model { name: name.into() }),
        // What a model takes is for its server to say: names tell only so
        // much.
        (Id::Effort, Some(level)) => {
            let level = Some(level).filter(|&l| l != DEFAULT);
            let level = level.map(str::to_owned);
            change(core, Change::Effort { level })
        }
        (Id::Resume, Some(name)) => {
            let session = name.to_owned();
            core.request(&Ask::Attach { session });
            Then::Wait
        }
        (Id::Usage, _) => {
            core.request(&Ask::Usage);
            Then::Wait
        }
        (Id::Exit, how) => Then::Exit(match how {
            Some("stop") => Exit::Stop,
            Some("background") if core.background => Exit::Background,
            _ => Exit::Ask,
        }),
    }
}

fn change(core: &mut Core, to: Change) -> Then {
    core.request(&Ask::Change { to, sure: false });
    Then::Wait
}

/// Say what `id` is set to, where nobody can choose.
pub(crate) fn state(id: Id, core: &Core, print: Print<'_>) {
    match id {
        Id::Model => {
            print(&[Span::new(&format!("model: {}", title(&core.model)), DIM)]);
            for offer in &core.offers {
                let name = match &*offer.name {
                    "" => String::new(),
                    name => format!("  {name}"),
                };
                print(&[
                    Span::plain("  "),
                    Span::plain(&offer.id),
                    Span::new(&name, DIM),
                ]);
            }
        }
        Id::Effort => {
            let levels = &core.model.efforts;
            let or = match &levels[..] {
                [] => String::new(),
                _ => format!(" (of {DEFAULT}, {})", levels.join(", ")),
            };
            let set = effort(&core.model);
            print(&[Span::new(&format!("effort: {set}{or}"), DIM)]);
        }
        _ => {}
    }
}

/// The line that gives command `id` this argument.
pub(crate) fn line(id: Id, argument: &str) -> String {
    let spec = COMMANDS.iter().find(|c| c.id == id);
    format!("/{} {argument}", spec.map_or("", |c| c.name))
}

/// What to ask to complete command `id`: each choice inserts an argument.
pub(crate) fn question(id: Id, core: &Core, list: Option<Vec<Suggestion>>) -> Question {
    let choice = |insert: &str, label: &str| Suggestion::labelled(insert, label);
    let hint = |none| match list.as_deref() {
        None => "looking\u{2026}",
        Some([]) => none,
        Some(_) => "type to search",
    };
    let (prompt, hint, choices) = match id {
        Id::Model => {
            let hint = if core.offers.is_empty() {
                "asking which there are\u{2026} (or type one)"
            } else {
                "type to search"
            };
            ("model: ", hint, Vec::new())
        }
        Id::Effort => ("effort: ", "how hard the model thinks", Vec::new()),
        Id::Resume => (
            "session: ",
            hint("there is no other"),
            list.unwrap_or_default(),
        ),
        Id::Rewind => (
            "back to before: ",
            hint("nothing was said yet"),
            list.unwrap_or_default(),
        ),
        _ => {
            let choices = vec![
                choice("background", "keep it running in the background")
                    .detail("/resume gets back to it"),
                choice("stop", "stop it and quit"),
            ];
            ("a reply is under way: ", "", choices)
        }
    };
    let values = values(id, core);
    let now = match id {
        Id::Model => core.model.name.as_deref(),
        _ => Some(effort(&core.model)),
    };
    let now = values.iter().position(|(value, _)| Some(*value) == now);
    let values = values.into_iter();
    Question {
        about: About::Command(id),
        prompt,
        hint,
        now: now.unwrap_or(0),
        choices: values
            .map(|(value, about)| choice(value, value).detail(about))
            .chain(choices)
            .collect(),
        free: matches!(id, Id::Model | Id::Effort),
    }
}

/// Answers to [`sure`].
pub(crate) const YES: &str = "yes";
pub(crate) const COMPACT: &str = "compact";

/// Whether to do that although it makes the prompt cache useless.
pub(crate) fn sure(to: Change, cached: u64, cost: Option<u64>, core: &Core) -> Question {
    let now = &core.model;
    let (prompt, yes, no) = match &to {
        Change::Effort { level: to } => (
            "this may break the prompt cache: ",
            format!("set effort to {}", level(to.as_deref())),
            effort(now),
        ),
        Change::Model { name } => (
            "this breaks the prompt cache: ",
            format!("switch to {name}"),
            now.name.as_deref().unwrap_or_default(),
        ),
    };
    Question {
        about: About::Sure(to),
        prompt,
        hint: "",
        now: 0,
        choices: vec![
            Suggestion::labelled(YES, yes).detail(again(cached, cost)),
            Suggestion::labelled(COMPACT, "compact first").detail("then it reads only a summary"),
            Suggestion::labelled("", format!("keep {no}")),
        ],
        free: false,
    }
}

/// The line that asks for that.
pub(crate) fn change_line(to: &Change) -> String {
    match to {
        Change::Model { name } => line(Id::Model, name),
        Change::Effort { level: to } => line(Id::Effort, level(to.as_deref())),
    }
}

/// The messages to go back to, the last first.
pub(crate) fn turns(turns: &[String]) -> Vec<Suggestion> {
    let turns = turns.iter().enumerate().rev();
    let turns = turns.map(|(i, text)| Suggestion::labelled((i + 1).to_string(), text));
    turns.collect()
}

pub(crate) fn session(s: &Info) -> Suggestion {
    let state = match (s.saved, s.busy, s.viewers) {
        (Some(age), ..) => ago(age),
        (_, true, 0) => "running in the background".to_owned(),
        (_, true, _) => "running".to_owned(),
        (_, false, 0) => "done".to_owned(),
        (_, false, _) => "open elsewhere".to_owned(),
    };
    let title = match &*s.title {
        "" => "(nothing said yet)",
        title => title,
    };
    // (Where it is too long, its start goes.)
    Suggestion::labelled(&*s.name, title).detail(format!("{} \u{b7} {state}", s.cwd))
}

/// How long ago that was.
fn ago(seconds: u64) -> String {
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

/// What can follow a command, and what to say about each.
pub(crate) fn values(id: Id, core: &Core) -> Vec<(&str, &str)> {
    match id {
        Id::Model => {
            let offers = core.offers.iter();
            offers.map(|o| (&*o.id, &*o.name)).collect()
        }
        Id::Effort => {
            let model = &core.model;
            let own = (!model.efforts.is_empty()).then_some(DEFAULT);
            let all = own
                .into_iter()
                .chain(model.efforts.iter().map(String::as_str));
            let now = effort(model);
            all.map(|level| (level, if level == now { "now" } else { "" }))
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
pub(crate) fn suggest<'a>(
    text: &str,
    cursor: usize,
    values: impl FnOnce(Id) -> Vec<(&'a str, &'a str)>,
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
                let at = value.find(typed)?;
                let item = Suggestion::labelled(value, value).detail(about);
                Some(hit(item, Some(at), typed))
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
        assert_eq!(names("/m", 2), Some((0, vec!["/model".into()])));
        assert_eq!(names("/exit", 5), None, "exactly a command: Enter submits");
        assert_eq!(names("/model x", 8), None, "nothing on offer");
        assert_eq!(names("a /m", 4), None, "not at the start");
        assert_eq!(names("/x", 2), Some((0, vec![])));
        let values = |id| match id {
            Id::Model => vec![("a/m-1", ""), ("a/m-12", "")],
            _ => vec![("high", ""), ("xhigh", "")],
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
