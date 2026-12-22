//! Slash commands: one table, how a line names one, the `/` menu, what each
//! asks of the hub and what it lets the user choose from. The front ends
//! print, and do what [`Then`] leaves to them.

use edit::Suggestion;
use paint::{Span, Style};
use proto::{Ask, Info};

use crate::core::{Core, title};
use crate::picker::{Question, hit};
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
        "[number]",
        "go on with another session",
    ),
    spec(Id::Usage, "usage", "", "tokens used by this conversation"),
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
            core.ask(&Ask::Clear);
            Then::Wait
        }
        (Id::Compact, focus) => {
            core.ask(&Ask::Compact {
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
        (Id::Model, Some(name)) => {
            core.ask(&Ask::Select {
                name: name.to_owned(),
                sure: false,
            });
            Then::Wait
        }
        // What a model takes is for its server to say: names tell only so
        // much.
        (Id::Effort, Some(level)) => {
            let level = Some(level).filter(|&l| l != DEFAULT);
            core.ask(&Ask::Effort {
                level: level.map(str::to_owned),
                sure: false,
            });
            Then::Wait
        }
        (Id::Resume, Some(number)) => match number.parse() {
            Ok(session) => {
                core.ask(&Ask::Attach { session });
                Then::Wait
            }
            Err(_) => Then::Failed(format!("no session {number}")),
        },
        (Id::Usage, _) => {
            core.ask(&Ask::Usage);
            Then::Wait
        }
        (Id::Exit, how) => Then::Exit(match how {
            Some("stop") => Exit::Stop,
            Some("background") if core.background => Exit::Background,
            _ => Exit::Ask,
        }),
    }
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
            let set = core.model.effort.as_deref().unwrap_or(DEFAULT);
            print(&[Span::new(&format!("effort: {set}{or}"), DIM)]);
        }
        _ => {}
    }
}

/// The name of command `id`.
pub(crate) fn name(id: Id) -> &'static str {
    let spec = COMMANDS.iter().find(|c| c.id == id);
    spec.map_or("", |c| c.name)
}

/// What to ask to complete command `id`: each choice inserts an argument.
pub(crate) fn question(id: Id, core: &Core, sessions: Option<&[Info]>) -> Question {
    let choice = |insert: &str, label: &str| Suggestion::labelled(insert, label);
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
        Id::Resume => {
            let hint = match sessions {
                None => "looking\u{2026}",
                Some([]) => "there is no other",
                Some(_) => "type to search",
            };
            let choices = sessions.unwrap_or_default().iter().map(session).collect();
            ("session: ", hint, choices)
        }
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
        _ => Some(core.model.effort.as_deref().unwrap_or(DEFAULT)),
    };
    let now = values.iter().position(|(value, _)| Some(*value) == now);
    let values = values.into_iter();
    Question {
        id,
        prompt,
        hint,
        now: now.unwrap_or(0),
        choices: values
            .map(|(value, about)| choice(value, value).detail(about))
            .chain(choices)
            .collect(),
        free: matches!(id, Id::Model | Id::Effort),
        sure: None,
    }
}

/// Answers to [`sure`].
pub(crate) const YES: &str = "yes";
pub(crate) const COMPACT: &str = "compact";

/// Whether to `ask` that although it makes the prompt cache useless.
pub(crate) fn sure(ask: Ask, cached: u64, cost: Option<u64>, core: &Core) -> Question {
    let now = &core.model;
    let or = |level: &Option<String>| level.as_deref().unwrap_or(DEFAULT).to_owned();
    let (id, prompt, yes, no) = match &ask {
        Ask::Effort { level, .. } => (
            Id::Effort,
            "this may break the prompt cache: ",
            format!("set effort to {}", or(level)),
            format!("keep {}", or(&now.effort)),
        ),
        Ask::Select { name, .. } => (
            Id::Model,
            "this breaks the prompt cache: ",
            format!("switch to {name}"),
            format!("keep {}", now.name.as_deref().unwrap_or_default()),
        ),
        _ => (Id::Model, "", String::new(), String::new()),
    };
    Question {
        id,
        prompt,
        hint: "",
        now: 0,
        choices: vec![
            Suggestion::labelled(YES, yes).detail(again(cached, cost)),
            Suggestion::labelled(COMPACT, "compact first").detail("then it reads only a summary"),
            Suggestion::labelled("", no),
        ],
        free: false,
        sure: Some(ask),
    }
}

/// The line that asks for `ask`.
pub(crate) fn line(ask: &Ask) -> String {
    match ask {
        Ask::Select { name, .. } => format!("/model {name}"),
        Ask::Effort { level, .. } => format!("/effort {}", level.as_deref().unwrap_or(DEFAULT)),
        _ => String::new(),
    }
}

fn session(s: &Info) -> Suggestion {
    let state = match (s.busy, s.viewers) {
        (true, 0) => "running in the background",
        (true, _) => "running",
        (false, 0) => "done",
        (false, _) => "open elsewhere",
    };
    let title = match &*s.title {
        "" => "(nothing said yet)",
        title => title,
    };
    // (Where it is too long, its start goes.)
    Suggestion::labelled(s.session.to_string(), title).detail(format!("{} \u{b7} {state}", s.cwd))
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
            let now = model.effort.as_deref().unwrap_or(DEFAULT);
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
