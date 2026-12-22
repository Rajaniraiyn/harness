//! Slash commands: one table, how a line names one, the `/` menu, what each
//! asks of the hub and what it lets the user choose from. The front ends
//! print, and do what [`Then`] leaves to them.

use edit::Suggestion;
use paint::{Span, Style};
use proto::{Ask, Info};

use crate::core::{Core, title};
use crate::picker::{Choice, Question};
use crate::transcript::{DIM, Print};

/// Which command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Id {
    Help,
    Clear,
    Model,
    Effort,
    Resume,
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
    spec(Id::Model, "model", "[id]", "choose the model"),
    spec(Id::Effort, "effort", "[level]", "how hard the model thinks"),
    spec(
        Id::Resume,
        "resume",
        "[number]",
        "go on with another session",
    ),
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
    /// Wait for the hub's answer.
    Wait(Wait),
    /// Let the user choose; or say what there is.
    Pick(Id),
    Exit(Exit),
}

/// What an answer will be about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Wait {
    /// The model or its effort: say what it is then.
    Model,
    /// The conversation starts over: so does the screen.
    Clear,
    /// Another session.
    Resume,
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
            Then::Wait(Wait::Clear)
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
            });
            Then::Wait(Wait::Model)
        }
        // What a model takes is for its server to say: names tell only so
        // much.
        (Id::Effort, Some(level)) => {
            let level = Some(level).filter(|&l| l != DEFAULT);
            core.ask(&Ask::Effort {
                level: level.map(str::to_owned),
            });
            Then::Wait(Wait::Model)
        }
        (Id::Resume, Some(number)) => match number.parse() {
            Ok(session) => {
                core.ask(&Ask::Attach { session });
                Then::Wait(Wait::Resume)
            }
            Err(_) => Then::Failed(format!("no session {number}")),
        },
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

/// What to ask to complete command `id`.
pub(crate) fn question(id: Id, core: &mut Core, sessions: Option<&[Info]>) -> Question {
    let mut question = Question {
        id,
        prompt: "",
        hint: "",
        choices: Vec::new(),
        now: 0,
        free: None,
    };
    let command = match id {
        Id::Model => {
            question.prompt = "model: ";
            question.hint = if core.offers.is_empty() {
                "asking which there are\u{2026} (or type one)"
            } else {
                "type to search"
            };
            question.free = Some("/model");
            "model"
        }
        Id::Effort => {
            question.prompt = "effort: ";
            question.hint = "how hard the model thinks";
            question.free = Some("/effort");
            "effort"
        }
        Id::Resume => {
            question.prompt = "session: ";
            question.hint = match sessions {
                None => "looking\u{2026}",
                Some([]) => "there is no other",
                Some(_) => "type to search",
            };
            question.choices = sessions.unwrap_or_default().iter().map(session).collect();
            return question;
        }
        _ => {
            question.prompt = "a reply is under way: ";
            let choice = |label: &str, run: &str| Choice {
                label: label.to_owned(),
                detail: String::new(),
                run: format!("/exit {run}"),
            };
            question.choices = vec![
                Choice {
                    detail: "/resume gets back to it".to_owned(),
                    ..choice("keep it running in the background", "background")
                },
                choice("stop it and quit", "stop"),
            ];
            return question;
        }
    };
    let now = match id {
        Id::Model => core.model.name.clone(),
        _ => Some(core.model.effort.as_deref().unwrap_or(DEFAULT).to_owned()),
    };
    question.choices = values(id, core)
        .into_iter()
        .map(|(label, detail)| Choice {
            run: format!("/{command} {label}"),
            label,
            detail,
        })
        .collect();
    let now = question
        .choices
        .iter()
        .position(|c| Some(&c.label) == now.as_ref());
    question.now = now.unwrap_or(0);
    question
}

fn session(s: &Info) -> Choice {
    let state = match (s.busy, s.viewers) {
        (true, 0) => "running in the background",
        (true, _) => "running",
        (false, 0) => "done",
        (false, _) => "open elsewhere",
    };
    Choice {
        label: match &*s.title {
            "" => "(nothing said yet)".to_owned(),
            title => title.to_owned(),
        },
        // (Where it is too long, its start goes.)
        detail: format!("{} \u{b7} {state}", s.cwd),
        run: format!("/resume {}", s.session),
    }
}

/// What can follow a command, and what to say about each.
pub(crate) fn values(id: Id, core: &mut Core) -> Vec<(String, String)> {
    match id {
        Id::Model => {
            core.discover();
            let offers = core.offers.iter();
            offers.map(|o| (o.id.clone(), o.name.clone())).collect()
        }
        Id::Effort => {
            let model = &core.model;
            let own = (!model.efforts.is_empty()).then_some(DEFAULT);
            let all = own
                .into_iter()
                .chain(model.efforts.iter().map(String::as_str));
            let now = model.effort.as_deref().unwrap_or(DEFAULT);
            let about = |level| if level == now { "now" } else { "" };
            all.map(|level| (level.to_owned(), about(level).to_owned()))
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
                    "/resume".into(),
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
