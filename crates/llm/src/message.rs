use alloc::borrow::{Cow, ToOwned as _};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::time::Duration;

use json::{Decode, Encode};

use crate::Provider;

/// One entry of a conversation. Entries are only ever appended. (What there is
/// most of is shared, not copied, when one is cloned.)
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Message {
    /// What the user said or showed.
    User(Vec<Part>),
    /// What the model said.
    Assistant(Arc<Reply>),
    /// The results of the previous reply's [`Reply::calls`], in their order.
    Tools(Arc<Vec<ToolResult>>),
}

impl Message {
    /// A user's message; one text is `Message::user("hi")`.
    pub fn user(content: impl Into<Part>) -> Self {
        Self::User(alloc::vec![content.into()])
    }
}

impl From<Reply> for Message {
    fn from(reply: Reply) -> Self {
        Self::Assistant(Arc::new(reply))
    }
}

impl From<Vec<ToolResult>> for Message {
    fn from(results: Vec<ToolResult>) -> Self {
        Self::Tools(Arc::new(results))
    }
}

/// A piece of input: from the user, or from a tool.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Part {
    /// Text.
    Text(String),
    /// A picture.
    Image(Image),
}

impl From<String> for Part {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl From<&str> for Part {
    fn from(text: &str) -> Self {
        Self::Text(text.to_owned())
    }
}

impl From<Image> for Part {
    fn from(image: Image) -> Self {
        Self::Image(image)
    }
}

/// A picture the model can look at.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Image {
    /// Its file, as it is (shared, not copied, when the message is cloned).
    Bytes {
        /// `image/png`, `image/jpeg`, `image/gif` or `image/webp`.
        media_type: &'static str,
        /// The file's bytes.
        data: Arc<[u8]>,
    },
    /// Where the provider can fetch it.
    Url(String),
}

impl Image {
    /// The image in `data`, if it starts like one of the formats every
    /// provider reads.
    pub fn from_bytes(data: impl Into<Arc<[u8]>>) -> Option<Self> {
        let data = data.into();
        let media_type = match &*data {
            [0x89, b'P', b'N', b'G', ..] => "image/png",
            [0xff, 0xd8, 0xff, ..] => "image/jpeg",
            [b'G', b'I', b'F', b'8', ..] => "image/gif",
            [
                b'R',
                b'I',
                b'F',
                b'F',
                _,
                _,
                _,
                _,
                b'W',
                b'E',
                b'B',
                b'P',
                ..,
            ] => "image/webp",
            _ => return None,
        };
        Some(Self::Bytes { media_type, data })
    }
}

impl core::fmt::Debug for Image {
    /// Without the bytes.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Bytes { media_type, data } => write!(f, "{media_type}, {} bytes", data.len()),
            Self::Url(url) => f.write_str(url),
        }
    }
}

/// A tool's answer to one call.
#[derive(Clone, Debug, Default, PartialEq, Eq, Encode, Decode)]
pub struct ToolResult {
    /// What the model gets to see.
    pub content: Vec<Part>,
    /// The call failed (or never ran).
    #[json(default)]
    pub is_error: bool,
}

impl ToolResult {
    /// It worked.
    pub fn ok(content: impl Into<Part>) -> Self {
        Self {
            content: alloc::vec![content.into()],
            is_error: false,
        }
    }

    /// It did not; why.
    pub fn error(why: impl Into<Part>) -> Self {
        Self {
            is_error: true,
            ..Self::ok(why)
        }
    }
}

/// Everything one response said, complete or not.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reply {
    /// The [name](crate::About::name) of the protocol it came through.
    pub protocol: &'static str,
    /// The server it came from ([`Provider::base`]).
    pub server: String,
    /// The server's id for it.
    pub id: String,
    /// The model that answered.
    pub model: String,
    /// The content, in order.
    pub content: Vec<Block>,
    /// Tokens used, as last reported.
    pub usage: Usage,
    /// How it ended.
    pub stop: Stop,
}

/// A piece of a reply.
///
/// `native` is what else the provider needs to see again to take the block
/// for its own: a signature, an item id, encrypted reasoning. It means
/// nothing elsewhere, and is never sent to another provider.
///
/// (Its JSON is that of a saved [`Message`], not any provider's.)
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[json(tag = "type")]
#[non_exhaustive]
pub enum Block {
    /// Prose.
    Text {
        /// The text.
        text: String,
        /// See [`Block`].
        #[json(default)]
        native: String,
    },
    /// Reasoning, or the summary of it the provider shows.
    Thinking {
        /// Readable text (may be empty).
        text: String,
        /// See [`Block`]. Empty where the provider gave nothing: the
        /// first-party ones refuse such reasoning, others want it back.
        #[json(default)]
        native: String,
    },
    /// The model wants a tool run.
    ToolCall {
        /// The provider's id for the call.
        id: String,
        /// Which tool.
        name: String,
        /// Its input: JSON text, exactly as it arrived (check before use).
        input: String,
        /// See [`Block`].
        #[json(default)]
        native: String,
    },
    /// Something this crate does not interpret, kept to send back as it was.
    Raw {
        /// Its type.
        kind: String,
        /// The whole block.
        json: String,
    },
}

impl Block {
    /// A block (a JSON object with a `type`) to keep as it is.
    pub(crate) fn raw(json: json::Raw<'_>) -> Result<Self, json::Error> {
        let kind = json::Reader::new(json.text()).open_tagged("type")?;
        Ok(Self::Raw {
            kind: kind.into_owned(),
            json: json.text().to_owned(),
        })
    }

    pub(crate) fn text(text: String) -> Self {
        Self::Text {
            text,
            native: String::new(),
        }
    }
}

/// How a reply ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Stop {
    /// It has not: the stream was cut, or cancelled.
    #[default]
    Unfinished,
    /// The model was done.
    End,
    /// The model waits for its tool calls' results.
    Tools,
    /// The output limit was reached.
    Length,
    /// The provider or the model declined; why, if it said.
    Refused(String),
    /// Another reason, by the provider's name for it.
    Other(String),
}

/// Token counts of one request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// Input tokens, cached ones included.
    pub input: u64,
    /// Of those, read from the provider's cache.
    pub cached: u64,
    /// Of those, written to it.
    pub written: u64,
    /// How long it keeps those, if it says.
    pub keeps: Option<Duration>,
    /// Output tokens.
    pub output: u64,
    /// At the vendor's list price, in billionths of a dollar; `None` if that
    /// is not known.
    pub cost: Option<u64>,
}

/// A tool the model may call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tool {
    /// Its name (`[a-zA-Z0-9_-]`, at most 64).
    pub name: Cow<'static, str>,
    /// What it does and when to use it.
    pub description: Cow<'static, str>,
    /// JSON Schema of its input (an object); [`json::Schema`] derives it.
    pub schema: Cow<'static, str>,
}

/// One tool call of a reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Call<'a> {
    /// Which tool.
    pub name: &'a str,
    /// Its input as it arrived.
    pub input: &'a str,
}

impl<'a> Call<'a> {
    /// The input, checked: one complete JSON object (no text at all means an
    /// empty one). `None`: do not run the tool.
    pub fn object(self) -> Option<&'a str> {
        let text = if self.input.is_empty() {
            "{}"
        } else {
            self.input
        };
        let raw: json::Raw<'_> = json::decode(text).ok()?;
        raw.text().starts_with('{').then_some(raw.text())
    }
}

impl Reply {
    /// Where the content that counts starts. When a provider hands a turn to
    /// another model half way, it marks the spot with a `fallback` block:
    /// thinking and tool calls before it are void.
    fn live(&self) -> usize {
        self.content
            .iter()
            .rposition(|b| matches!(b, Block::Raw { kind, .. } if kind == "fallback"))
            .unwrap_or(0)
    }

    /// The tool calls to answer. None unless the model stopped to wait for
    /// them.
    pub fn calls(&self) -> impl Iterator<Item = Call<'_>> {
        let from = if self.stop == Stop::Tools {
            self.live()
        } else {
            self.content.len()
        };
        self.content[from..].iter().filter_map(|b| match b {
            Block::ToolCall { name, input, .. } => Some(Call { name, input }),
            _ => None,
        })
    }

    /// Whether `to` said it: only that server knows its ids, signatures and
    /// sealed reasoning.
    pub(crate) fn is_from(&self, to: &Provider) -> bool {
        self.protocol == to.protocol.about().name && self.server == to.base
    }

    /// The blocks to send back to `to`.
    ///
    /// - A refused reply, or one the server withdrew: nothing.
    /// - One that was cut: only its text. Partial thinking and calls mean
    ///   nothing to the model.
    /// - Tool calls: exactly those of [`calls`](Self::calls), which the log
    ///   answers.
    /// - Thinking and raw blocks: only to the server they came from, and
    ///   thinking only ahead of something else.
    /// - Blank text: never (providers refuse it).
    pub fn replay<'a>(&'a self, to: &Provider) -> impl Iterator<Item = &'a Block> + use<'a> {
        let own = self.is_from(to);
        let live = self.live();
        let (text, rest) = match self.stop {
            Stop::Refused(_) => (false, false),
            Stop::Unfinished => (true, false),
            _ => (true, true),
        };
        let calls = self.stop == Stop::Tools;
        let keep = move |(i, b): (usize, &'a Block)| match b {
            Block::Text { text: t, .. } => text && !t.trim().is_empty(),
            Block::ToolCall { .. } => calls && i >= live,
            Block::Thinking { text, native } => {
                rest && own && i >= live && !(native.is_empty() && text.is_empty())
            }
            Block::Raw { kind, .. } => rest && own && (i >= live || kind == "fallback"),
        };
        let blocks = self.content.iter().enumerate();
        let end = blocks
            .clone()
            .rfind(|&(i, b)| !matches!(b, Block::Thinking { .. }) && keep((i, b)))
            .map_or(0, |(i, _)| i + 1);
        blocks
            .take(end)
            .filter(move |&(i, b)| keep((i, b)))
            .map(|(_, b)| b)
    }

    /// The reply's text, its blocks joined.
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|b| match b {
                Block::Text { text, .. } => Some(&**text),
                _ => None,
            })
            .collect()
    }
}
