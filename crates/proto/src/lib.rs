//! What a front end (a terminal, later a GUI) and the hub say to each
//! other, and how it goes over a byte stream (pure).
//!
//! Both ends are the same program, so a message is its fields and nothing
//! else ([`Wire`]). A front end sends [`Ask`]s, [`Ask::Open`] first; the hub sends
//! [`Tell`]s. A session is one ordered log of [`Event`]s: whoever attaches
//! gets the log so far and then what is added to it, so all who watch a
//! session see the same.
//!
//! A front end shows things and takes input, and that is all. What a line
//! means, which commands there are and what they need to know, what fits
//! where the cursor is, what was entered before and what still waits is the
//! hub's to say, and the same in all of them.
#![forbid(unsafe_code)]

mod link;
mod pipe;
mod wire;
pub mod words;

#[cfg(test)]
mod verify;

pub use link::Link;
pub use pipe::{Pipe, pipe};
pub use wire::{Rest, Wire, written};

use std::fmt;
use std::num::ParseIntError;
use std::str::FromStr;

use wire::wire;

/// Changes when what is said here does: both sides must have the same one.
pub const VERSION: u64 = 12;

/// Who said what no viewer did: a tool, about something it left running.
pub const NOBODY: u64 = 0;

/// Who said what was said before the session was taken up again.
pub const EARLIER: u64 = u64::MAX;

/// A session's number: no viewer's, and no count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(test, derive(bolero::TypeGenerator))]
#[expect(clippy::exhaustive_structs, reason = "a number with a name")]
pub struct SessionId(pub u64);

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for SessionId {
    type Err = ParseIntError;

    fn from_str(s: &str) -> Result<Self, ParseIntError> {
        s.parse().map(Self)
    }
}

impl Wire for SessionId {
    fn put(&self, out: &mut Vec<u8>) {
        self.0.put(out);
    }

    fn take(from: &mut wire::Rest<'_>) -> Self {
        Self(u64::take(from))
    }
}

/// An environment variable.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(bolero::TypeGenerator))]
#[expect(clippy::exhaustive_structs, reason = "both sides write it out")]
pub struct Var {
    /// Its name.
    pub name: String,
    /// Its value.
    pub value: String,
}

wire!(struct Var { name, value });

/// Where and as what a session runs.
#[derive(Clone, Default, PartialEq, Eq)]
#[cfg_attr(test, derive(bolero::TypeGenerator))]
#[expect(clippy::exhaustive_structs, reason = "both sides write it out")]
pub struct Open {
    /// Its working directory.
    pub cwd: String,
    /// Its environment: what the tools run with, keys included.
    pub env: Vec<Var>,
}

wire!(struct Open { cwd, env });

/// (Not the values: there are keys among them.)
impl std::fmt::Debug for Open {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Open")
            .field("cwd", &self.cwd)
            .field("env", &self.env.len())
            .finish()
    }
}

/// What a front end asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(bolero::TypeGenerator))]
#[expect(clippy::exhaustive_enums, reason = "the hub answers all of it")]
pub enum Ask {
    /// A new session. Always first; answered by [`Tell::Opened`], or by a
    /// [`Tell::Note`] that says why not.
    Open {
        /// Its place.
        open: Open,
    },
    /// The user entered this. The model hears it ([`Event::Said`]) before its
    /// next request, during a reply too; or it is a command, which waits for
    /// the reply to end ([`Tell::Ran`]). Either way a [`Tell::State`] says
    /// that it is taken care of.
    Enter {
        /// All of it.
        text: String,
    },
    /// Take back what you entered and nobody did anything about yet; answered
    /// by [`Tell::Unsaid`]. A [`Tell::State`] follows.
    Unsay,
    /// Stop the reply; nothing if there is none. What it did not hear begins
    /// the next one. A [`Tell::State`] follows.
    Cancel,
    /// The answer to a [`Tell::Question`]. A [`Tell::State`] follows.
    Answer {
        /// Which question.
        nth: u64,
        /// The [value](Choice::value) of a choice, or other text where that
        /// is [an answer too](Question::free); nothing to leave it.
        value: Option<String>,
    },
    /// What could be entered here? Answered by [`Tell::Suggestions`], again
    /// whenever more is known, until the next of these or a line is entered;
    /// of several at once, the last is. There is something only for an input
    /// that begins with a `/`, and behind an `@`: else, no need to ask.
    Suggest {
        /// To tell the answers apart: they have the same.
        nth: u64,
        /// The input before the cursor: its end, if it is long,
        text: String,
        /// and how many bytes of it are left out.
        at: u64,
    },
    /// The user took this suggestion: it is worth more from now on.
    Took {
        /// What it [inserted](Choice::value).
        value: String,
    },
    /// What was entered in earlier sessions; answered by [`Tell::History`].
    History,
    /// The user is up to something: get ready.
    Warm,
    /// Leave: [`Tell::Bye`], and then the stream closes. The session ends,
    /// unless others watch it. A [`Tell::State`] follows if it does not come
    /// to that.
    Leave {
        /// The user can be asked how, should a reply be under way. (Else it
        /// goes on without them, if it can.)
        ask: bool,
    },
}

wire!(enum Ask as AskTag {
    Open { open },
    Enter { text },
    Unsay {},
    Cancel {},
    Answer { nth, value },
    Suggest { nth, text, at },
    Took { value },
    History {},
    Warm {},
    Leave { ask }
});

/// Something to choose.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(test, derive(bolero::TypeGenerator))]
#[expect(clippy::exhaustive_structs, reason = "both sides write it out")]
pub struct Choice {
    /// What choosing it means: the answer, or the text to insert. (One that
    /// ends without a space may be gone on with: a folder.)
    pub value: String,
    /// What to show.
    pub label: String,
    /// And what to show less of, beside it.
    pub detail: String,
    /// Where characters of the label are that the user typed,
    pub marks: Vec<usize>,
    /// and of the detail.
    pub detail_marks: Vec<usize>,
    /// Shown in place of the inserted text, which stays in one piece.
    pub token: Option<String>,
}

wire!(struct Choice { value, label, detail, marks, detail_marks, token });

impl Choice {
    /// `label`, which means `value`.
    pub fn new(value: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
            ..Self::default()
        }
    }

    /// With this beside it.
    #[must_use]
    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }
}

/// Something the user is to decide.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(test, derive(bolero::TypeGenerator))]
#[expect(clippy::exhaustive_structs, reason = "both sides write it out")]
pub struct Question {
    /// What it is about: the name of the command it completes, or [`SURE`].
    pub about: String,
    /// The question.
    pub prompt: String,
    /// What to say while nothing is typed.
    pub hint: String,
    /// What there is to choose.
    pub choices: Vec<Choice>,
    /// The value it has now, if any.
    pub now: String,
    /// Other text is an answer too.
    pub free: bool,
    /// More choices are on their way: the question comes again, with them.
    pub more: bool,
}

wire!(struct Question { about, prompt, hint, choices, now, free, more });

/// [`Question::about`] whether to do what was asked for. The first choice
/// is yes.
pub const SURE: &str = "sure";

/// Who answers, and how.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(test, derive(bolero::TypeGenerator))]
#[expect(clippy::exhaustive_structs, reason = "both sides write it out")]
pub struct Model {
    /// `provider/id`; nothing without a model.
    pub name: Option<String>,
    /// How hard it thinks, if that is set.
    pub effort: Option<String>,
}

wire!(struct Model { name, effort });

impl fmt::Display for Model {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(name) = &self.name else {
            return f.write_str("no model (choose one with /model)");
        };
        f.write_str(name)?;
        match &self.effort {
            Some(effort) => write!(f, " \u{b7} {effort} effort"),
            None => Ok(()),
        }
    }
}

/// Token counts, over all requests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(test, derive(bolero::TypeGenerator))]
#[expect(clippy::exhaustive_structs, reason = "both sides write it out")]
pub struct Usage {
    /// Input tokens, cached ones included.
    pub input: u64,
    /// Of those, read from the provider's cache.
    pub cached: u64,
    /// Output tokens.
    pub output: u64,
    /// What is known of the cost, in billionths of a dollar.
    pub cost: u64,
    /// Not all of it is.
    pub more: bool,
}

wire!(struct Usage { input, cached, output, cost, more });

/// What the hub says.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(bolero::TypeGenerator))]
#[expect(clippy::exhaustive_enums, reason = "front ends show all of it")]
pub enum Tell {
    /// You watch this session. Its model and its log follow.
    Opened {
        /// Its number.
        session: SessionId,
        /// Your number in it (see [`Event::Said`]).
        viewer: u64,
        /// What there is to know about it, if anything.
        note: String,
        /// It goes on from this one, whose log you have: only what is new
        /// follows.
        from: Option<SessionId>,
    },
    /// The model, now and whenever it changes.
    Model {
        /// It.
        model: Model,
    },
    /// Where things are, after all that was told before.
    State {
        /// How many of your asks that takes into account: [`Ask::Enter`],
        /// [`Ask::Unsay`], [`Ask::Cancel`], [`Ask::Answer`], [`Ask::Leave`].
        seen: u64,
        /// A reply is under way.
        busy: bool,
        /// What you entered that waits, first to last.
        waits: Vec<String>,
        /// About how many tokens the conversation is long,
        context: u64,
        /// and how many the model reads; 0 if nobody knows.
        window: u64,
    },
    /// This command of yours is run now. What comes of it follows.
    Ran {
        /// The line.
        text: String,
    },
    /// What came of a command, in a line.
    Note {
        /// It.
        text: String,
        /// It did not work.
        failed: bool,
    },
    /// The commands there are.
    Help {
        /// They, and what they do.
        commands: Vec<Choice>,
    },
    /// The user is to decide something. What they enter meanwhile waits.
    Question {
        /// Which question, for the [answer](Ask::Answer). The same one may
        /// come again with other choices; one that was answered is over.
        nth: u64,
        /// It.
        question: Question,
    },
    /// What could be entered at the cursor.
    Suggestions {
        /// Of the [`Ask::Suggest`] it answers.
        nth: u64,
        /// Where in the input it goes, up to the cursor.
        start: u64,
        /// The best first; there may be none.
        choices: Vec<Choice>,
    },
    /// What was entered in earlier sessions.
    History {
        /// Oldest first.
        lines: Vec<String>,
    },
    /// What you entered and take back.
    Unsaid {
        /// First to last.
        texts: Vec<String>,
    },
    /// Leave now. The hub closes the stream when the session has ended.
    Bye {
        /// It goes on without you.
        background: bool,
    },
    /// The log goes on.
    Event {
        /// With this.
        event: Event,
    },
}

wire!(enum Tell as TellTag {
    Opened { session, viewer, note, from },
    Model { model },
    State { seen, busy, waits, context, window },
    Ran { text },
    Note { text, failed },
    Help { commands },
    Question { nth, question },
    Suggestions { nth, start, choices },
    History { lines },
    Unsaid { texts },
    Bye { background },
    Event { event }
});

/// An entry of a session's log.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(bolero::TypeGenerator))]
#[expect(clippy::exhaustive_enums, reason = "front ends show all of it")]
pub enum Event {
    /// A user said this, and the model hears it: a turn begins, or goes on
    /// with it.
    Said {
        /// Which viewer, or [`NOBODY`].
        by: u64,
        /// The message.
        text: String,
    },
    /// More of the model's prose.
    Text {
        /// It.
        text: String,
    },
    /// More of its reasoning.
    Thinking {
        /// It.
        text: String,
    },
    /// It is writing a call to this tool.
    Calling {
        /// The tool.
        name: String,
    },
    /// Tool call `nth` starts.
    Started {
        /// Its number in the reply.
        nth: u64,
        /// What it is about.
        title: String,
    },
    /// More output of call `nth`.
    Output {
        /// Its number in the reply.
        nth: u64,
        /// The new output.
        text: String,
    },
    /// Call `nth` is done.
    Finished {
        /// Its number in the reply.
        nth: u64,
        /// The first line of what went wrong, if it failed.
        error: Option<String>,
    },
    /// A request failed; it is sent again in a while.
    Retrying {
        /// How long, in milliseconds.
        wait: u64,
        /// What went wrong.
        error: String,
    },
    /// The turn is over.
    Done {
        /// Why it did not end well.
        error: Option<String>,
        /// Tokens of the turn.
        usage: Usage,
    },
    /// A user stopped the turn.
    Cancelled {
        /// Tokens of the turn.
        usage: Usage,
    },
    /// A turn begins that sums the conversation up. Nobody spoke.
    Compacting {
        /// Nobody asked either: the session is idle, and the provider's
        /// cache about to forget the conversation.
        idle: bool,
    },
    /// In the middle of a turn: the conversation is about as long as the model
    /// can read, and is summed up before it goes on.
    Shortening,
    /// The conversation is its summary now. The turn goes on, or is
    /// [over](Self::Done) if it was for that.
    Compacted {
        /// About how many tokens the conversation was long,
        from: u64,
        /// and is.
        to: u64,
    },
    /// The conversation goes on from before a message.
    Rewound {
        /// Which viewer wanted that.
        by: u64,
        /// The message.
        text: String,
    },
    /// The conversation starts over.
    Cleared,
    /// The conversation is not saved from here on.
    Unsaved {
        /// Why.
        error: String,
    },
}

wire!(enum Event as EventTag {
    Said { by, text },
    Text { text },
    Thinking { text },
    Calling { name },
    Started { nth, title },
    Output { nth, text },
    Finished { nth, error },
    Retrying { wait, error },
    Done { error, usage },
    Cancelled { usage },
    Compacting { idle },
    Shortening {},
    Compacted { from, to },
    Rewound { by, text },
    Cleared {},
    Unsaved { error }
});

/// [`Tell::Event`] with an `event` that stays where it is, written.
pub fn event_message(event: &Event) -> Vec<u8> {
    let mut out = vec![TellTag::Event as u8];
    event.put(&mut out);
    out
}

impl Event {
    /// Append `next` if it only continues this one; else give it back.
    ///
    /// # Errors
    /// `next`, which stands on its own.
    pub fn join(&mut self, next: Self) -> Result<(), Self> {
        match (self, next) {
            (Self::Text { text }, Self::Text { text: more })
            | (Self::Thinking { text }, Self::Thinking { text: more }) => text.push_str(&more),
            (Self::Output { nth, text }, Self::Output { nth: n, text: more }) if *nth == n => {
                text.push_str(&more);
            }
            (_, next) => return Err(next),
        }
        Ok(())
    }

    /// About how much memory it takes.
    pub fn size(&self) -> usize {
        let text = match self {
            Self::Said { text, .. }
            | Self::Rewound { text, .. }
            | Self::Text { text }
            | Self::Thinking { text }
            | Self::Output { text, .. } => text.len(),
            Self::Started { title, .. } => title.len(),
            _ => 0,
        };
        size_of::<Self>() + text
    }
}
