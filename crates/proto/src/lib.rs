//! What a front end (a terminal, later a GUI) and the hub say to each
//! other, and how it goes over a byte stream (pure).
//!
//! One JSON object a line each way, so anything that can open the stream can
//! take part. A front end sends [`Ask`]s, [`Ask::Open`] first; the hub sends
//! [`Tell`]s. A session is one ordered log of [`Event`]s: whoever attaches
//! gets the log so far and then what is added to it, so all who watch a
//! session see the same.
#![forbid(unsafe_code)]

mod link;
mod pipe;

#[cfg(test)]
mod verify;

pub use link::Link;
pub use pipe::{Pipe, pipe};

use std::fmt;
use std::num::ParseIntError;
use std::str::FromStr;

use json::{Decode, Encode};

/// Changes when what is said here does: both sides must have the same one.
pub const VERSION: u64 = 8;

/// Who said what no viewer did: a tool, about something it left running.
pub const NOBODY: u64 = 0;

/// Who said what was said before the session was taken up again.
pub const EARLIER: u64 = u64::MAX;

/// A session's number: no viewer's, and no count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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

impl Encode for SessionId {
    fn encode(&self, w: &mut json::Writer) {
        self.0.encode(w);
    }
}

impl<'a> Decode<'a> for SessionId {
    fn decode(r: &mut json::Reader<'a>) -> Result<Self, json::Error> {
        u64::decode(r).map(Self)
    }
}

/// An environment variable.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[expect(clippy::exhaustive_structs, reason = "both sides write it out")]
pub struct Var {
    /// Its name.
    pub name: String,
    /// Its value.
    pub value: String,
}

/// Where and as what a session runs.
#[derive(Clone, Default, PartialEq, Eq, Encode, Decode)]
#[expect(clippy::exhaustive_structs, reason = "both sides write it out")]
pub struct Open {
    /// [`VERSION`].
    pub version: u64,
    /// Its working directory.
    pub cwd: String,
    /// Its environment: what the tools run with, keys included.
    pub env: Vec<Var>,
}

/// (Not the values: there are keys among them.)
impl std::fmt::Debug for Open {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Open")
            .field("version", &self.version)
            .field("cwd", &self.cwd)
            .field("env", &self.env.len())
            .finish()
    }
}

/// What a front end asks for.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[json(tag = "ask")]
#[expect(clippy::exhaustive_enums, reason = "the hub answers all of it")]
pub enum Ask {
    /// A new session. Always first; answered by [`Tell::Opened`].
    Open {
        /// Its place.
        open: Open,
    },
    /// Watch this session instead; answered by [`Tell::Opened`] or
    /// [`Tell::Answer`].
    Attach {
        /// Its [name](Info::name): that of a running one or a saved one.
        session: String,
    },
    /// Say this to the model: [`Event::Said`] once it hears it. During a
    /// reply that is before its next request.
    Say {
        /// The message.
        text: String,
    },
    /// Take back what you said and the model did not hear; answered by
    /// [`Tell::Unsaid`].
    Unsay,
    /// Stop the reply; nothing if there is none. What it did not hear begins
    /// the next one.
    Cancel,
    /// Forget the conversation: [`Event::Cleared`].
    Clear,
    /// Sum the conversation up and go on with only that:
    /// [`Event::Compacting`], or [`Tell::Answer`] if it cannot be.
    Compact {
        /// What to take care to keep.
        focus: Option<String>,
    },
    /// Where the conversation can go back to; answered by [`Tell::Turns`].
    Turns,
    /// Go back to before a message: [`Event::Rewound`], or [`Tell::Answer`]
    /// if that cannot be. Files stay as they are.
    Rewind {
        /// Which of the [`Tell::Turns`], from 0.
        to: u64,
    },
    /// Go on in a new session that has come as far as this one, which stays;
    /// answered by [`Tell::Opened`] or [`Tell::Answer`].
    Fork,
    /// Change who answers, or how; answered by [`Tell::Answer`] or
    /// [`Tell::Sure`].
    Change {
        /// To what.
        to: Change,
        /// Whatever it costs.
        sure: bool,
    },
    /// Which models there are; answered by [`Tell::Offers`].
    Discover,
    /// Which sessions there are; answered by [`Tell::Sessions`].
    Sessions,
    /// The tokens used; answered by [`Tell::Usage`].
    Usage,
    /// The user is up to something: get ready.
    Warm,
    /// End the session, unless others watch it. (Closing the stream only
    /// stops watching.) The hub closes the stream when it is done.
    Quit,
}

/// Another model, or another way to use it.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[json(tag = "what")]
#[expect(clippy::exhaustive_enums, reason = "the hub does all of it")]
pub enum Change {
    /// Let this model answer.
    Model {
        /// `id` or `provider/id`.
        name: String,
    },
    /// Let it think this hard (as it likes, if left out).
    Effort {
        /// One of [`Model::efforts`], or another it may take.
        level: Option<String>,
    },
}

/// Who answers, and how.
#[derive(Clone, Debug, Default, PartialEq, Eq, Encode, Decode)]
#[expect(clippy::exhaustive_structs, reason = "both sides write it out")]
pub struct Model {
    /// `provider/id`; nothing without a model.
    pub name: Option<String>,
    /// The efforts it is known to take, least first.
    pub efforts: Vec<String>,
    /// The one set.
    pub effort: Option<String>,
}

/// A model on offer.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[expect(clippy::exhaustive_structs, reason = "both sides write it out")]
pub struct Offer {
    /// `provider/id`.
    pub id: String,
    /// What people call it; may be empty.
    pub name: String,
}

/// A session, for a list of them.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[expect(clippy::exhaustive_structs, reason = "both sides write it out")]
pub struct Info {
    /// Its number while it runs, else what it is called on disk.
    pub name: String,
    /// Its working directory.
    pub cwd: String,
    /// How it began.
    pub title: String,
    /// How long ago it was saved, in seconds, if it does not run.
    pub saved: Option<u64>,
    /// A reply is under way.
    pub busy: bool,
    /// How many watch it.
    pub viewers: u64,
}

/// Token counts, over all requests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Encode, Decode)]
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

/// What the hub says.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[json(tag = "tell")]
#[expect(clippy::exhaustive_enums, reason = "front ends show all of it")]
pub enum Tell {
    /// You watch this session. Its model and its log follow.
    Opened {
        /// Its number.
        session: SessionId,
        /// Your number in it (see [`Event::Said`]).
        viewer: u64,
        /// It can go on without anybody watching.
        background: bool,
        /// Sessions in the same place that nobody watches.
        left: u64,
        /// It goes on from this one, whose log you have: only what is new
        /// follows.
        from: Option<SessionId>,
    },
    /// The model, now and whenever it changes.
    Model {
        /// It.
        model: Model,
    },
    /// The answer to what has no other: done, or what went wrong.
    Answer {
        /// What went wrong.
        error: Option<String>,
    },
    /// Not done yet: the provider has the conversation in its cache, and
    /// would have to read it again.
    Sure {
        /// What was asked for; [`Ask::Change::sure`] has it done.
        to: Change,
        /// How many tokens it has there.
        cached: u64,
        /// What reading them again costs, in billionths of a dollar, if
        /// known.
        cost: Option<u64>,
    },
    /// The models on offer.
    Offers {
        /// They.
        models: Vec<Offer>,
        /// Why some may be missing.
        errors: Vec<String>,
    },
    /// The sessions there are.
    Sessions {
        /// They.
        sessions: Vec<Info>,
    },
    /// The messages a turn began with.
    Turns {
        /// Their beginnings, first to last.
        turns: Vec<String>,
    },
    /// Messages of yours that the model never hears of. They come after the
    /// first `kept` it did not hear, which a request has already.
    Unsaid {
        /// How many it still hears.
        kept: u64,
        /// Those taken back.
        texts: Vec<String>,
    },
    /// The tokens used.
    Usage {
        /// Input tokens of the last request: how long the conversation is.
        context: u64,
        /// All of the conversation's.
        usage: Usage,
    },
    /// The log goes on.
    Event {
        /// With this.
        event: Event,
    },
}

/// An entry of a session's log.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[json(tag = "type")]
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
    /// That turn is over, and the conversation is its summary.
    Compacted {
        /// About how many tokens the conversation was long,
        from: u64,
        /// and is.
        to: u64,
        /// Tokens of the turn.
        usage: Usage,
    },
    /// In the middle of a turn: the conversation is about as long as the model
    /// can read, and is summed up before it goes on.
    Shortening,
    /// It was, and the turn goes on.
    Shortened {
        /// About how many tokens it was long,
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

/// [`Tell::Event`] with an `event` that stays where it is, encoded.
pub fn event_line(event: &Event) -> String {
    #[derive(Encode)]
    #[json(tag = "tell", name = "event")]
    struct Borrowed<'a> {
        event: &'a Event,
    }
    json::encode(&Borrowed { event })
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
