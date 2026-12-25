//! What a line says.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use json::{Decode, Encode, Raw, Reader, Writer};

/// A session's name: when it began, and chance. Sorts by time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Id {
    /// Milliseconds since the Unix epoch, 48 bits of it.
    ms: u64,
    random: u32,
}

impl Id {
    pub(crate) fn new(now: Duration, random: u32) -> Self {
        let ms = millis(now) & 0xffff_ffff_ffff;
        Self { ms, random }
    }

    /// The end of it, enough to tell it from others.
    pub fn short(self) -> String {
        format!("{:08x}", self.random)
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:012x}-{:08x}", self.ms, self.random)
    }
}

/// It is no session's name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct NoId;

impl fmt::Display for NoId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not the name of a session")
    }
}

impl std::error::Error for NoId {}

impl FromStr for Id {
    type Err = NoId;

    /// Exactly what is [displayed](fmt::Display): it becomes a file's name.
    fn from_str(s: &str) -> Result<Self, NoId> {
        let (ms, random) = s.split_once('-').ok_or(NoId)?;
        let id = Self {
            ms: u64::from_str_radix(ms, 16).map_err(|_| NoId)?,
            random: u32::from_str_radix(random, 16).map_err(|_| NoId)?,
        };
        (id.to_string() == s).then_some(id).ok_or(NoId)
    }
}

impl Encode for Id {
    fn encode(&self, w: &mut Writer) {
        w.string(&self.to_string());
    }
}

impl<'a> Decode<'a> for Id {
    fn decode(r: &mut Reader<'a>) -> Result<Self, json::Error> {
        let at = *r;
        r.string()?
            .parse()
            .or_else(|_| at.fail("expected a session's name"))
    }
}

/// The entry of another session a session goes on from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Encode, Decode)]
#[expect(clippy::exhaustive_structs, reason = "a place, by two names")]
pub struct Origin {
    /// The other session.
    pub session: Id,
    /// Its entry.
    pub entry: u64,
}

/// The first line. What a session was started with has no place in it: there
/// are keys in an environment.
#[derive(Debug, Encode, Decode)]
#[json(tag = "type", name = "session")]
pub(crate) struct Header<'a> {
    pub(crate) cwd: Cow<'a, str>,
    pub(crate) from: Option<Origin>,
}

/// What an entry is about. `M` is a message: something to write, or JSON that
/// was read.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Body<'a, M> {
    /// Something was said.
    Message(M),
    /// This message takes the place of all before it: the model sees nothing
    /// earlier.
    Summary(M),
    /// What the conversation is had with from here on: its instructions, its
    /// tools.
    Setup(M),
    /// Nothing: a user begins a turn with the next message.
    Turn,
    /// Nothing: it only makes another entry the one to go on from
    /// ([`Session::rewind`](crate::Session::rewind)).
    Head,
    /// What the session is called from here on.
    Title(Cow<'a, str>),
    /// Who answers from here on, and how.
    Model {
        /// By the name the user knows (`anthropic/claude-opus-5-6`).
        model: Cow<'a, str>,
        /// How hard it thinks; its default if `None`.
        effort: Option<Cow<'a, str>>,
    },
}

/// One line.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Entry<'a> {
    /// Its number: from 1, and always above those of earlier lines.
    pub id: u64,
    /// The entry it follows. 0 is the session's beginning (and what it
    /// [goes on from](Origin)); `None`: nothing, it starts over.
    pub parent: Option<u64>,
    /// When it was written, since the Unix epoch.
    pub at: Duration,
    /// `None`: this version does not know it.
    pub body: Option<Body<'a, Raw<'a>>>,
}

pub(crate) fn millis(at: Duration) -> u64 {
    u64::try_from(at.as_millis()).unwrap_or(u64::MAX)
}

/// The entry as a line. Its number comes early: whoever is looking for
/// another one reads no further.
pub(crate) fn write(
    id: u64,
    parent: Option<u64>,
    now: Duration,
    body: &Body<'_, &dyn Encode>,
) -> String {
    let kind = match body {
        Body::Message(_) => "message",
        Body::Summary(_) => "summary",
        Body::Setup(_) => "setup",
        Body::Turn => "turn",
        Body::Head => "head",
        Body::Title(_) => "title",
        Body::Model { .. } => "model",
    };
    let mut w = Writer::with_capacity(256);
    w.lit("{\"type\":\"");
    w.lit(kind);
    w.lit("\",\"id\":");
    id.encode(&mut w);
    if let Some(parent) = parent {
        w.lit(",\"parent\":");
        parent.encode(&mut w);
    }
    w.lit(",\"at\":");
    millis(now).encode(&mut w);
    match body {
        Body::Message(m) | Body::Summary(m) => {
            w.lit(",\"message\":");
            m.encode(&mut w);
        }
        Body::Setup(setup) => {
            w.lit(",\"setup\":");
            setup.encode(&mut w);
        }
        Body::Turn | Body::Head => {}
        Body::Title(title) => {
            w.lit(",\"title\":");
            w.string(title);
        }
        Body::Model { model, effort } => {
            w.lit(",\"model\":");
            w.string(model);
            if let Some(effort) = effort {
                w.lit(",\"effort\":");
                w.string(effort);
            }
        }
    }
    w.lit("}\n");
    w.finish()
}

/// The entry in `line`, if it is whole.
pub(crate) fn read(line: &[u8]) -> Option<Entry<'_>> {
    // (Not derived: that would pass over a message, which is nearly all there
    // is, once more.)
    const NAMES: [&str; 9] = [
        "type", "id", "parent", "at", "effort", "message", "setup", "title", "model",
    ];
    let mut r = Reader::new(str::from_utf8(line).ok()?);
    let (mut kind, mut id, mut parent, mut at) = (None, None, None, None);
    let (mut raw, mut text, mut effort) = (None::<Raw<'_>>, None, None);
    r.open(b'{').ok()?;
    while let Some(name) = r.field(&NAMES).ok()? {
        match name {
            0 => kind = Some(r.string().ok()?),
            1 => id = Some(u64::decode(&mut r).ok()?),
            2 => parent = Option::decode(&mut r).ok()?,
            3 => at = Option::decode(&mut r).ok()?,
            4 => effort = Option::decode(&mut r).ok()?,
            5 | 6 => raw = Option::decode(&mut r).ok()?,
            _ => text = Option::decode(&mut r).ok()?,
        }
    }
    r.end().ok()?;
    let body = match &*kind? {
        "message" => raw.map(Body::Message),
        "summary" => raw.map(Body::Summary),
        "setup" => raw.map(Body::Setup),
        "turn" => Some(Body::Turn),
        "head" => Some(Body::Head),
        "title" => text.map(Body::Title),
        "model" => text.map(|model| Body::Model { model, effort }),
        _ => None,
    };
    Some(Entry {
        id: id?,
        parent,
        at: Duration::from_millis(at.unwrap_or(0)),
        body,
    })
}

/// Its number alone. (What follows it is not looked at.)
pub(crate) fn number(line: &[u8]) -> Option<u64> {
    let mut r = Reader::new(str::from_utf8(line).ok()?);
    r.open_tagged("type").ok()?;
    r.field(&["id"]).ok()??;
    u64::decode(&mut r).ok()
}

/// The title in it, if it is about that.
pub(crate) fn title(line: &[u8]) -> Option<Cow<'_, str>> {
    let mut r = Reader::new(str::from_utf8(line).ok()?);
    if r.open_tagged("type").ok()? != "title" {
        return None;
    }
    r.field(&["title"]).ok()??;
    r.string().ok()
}

/// The folder of sessions started in `cwd`: for people, the end of its path;
/// for us, a hash of all of it. (Case and length are not the same everywhere,
/// and `a/b` is not `a-b`.)
pub(crate) fn folder(cwd: &str) -> String {
    const SHOWN: usize = 64;
    // FNV-1a: the same in every version. Two directories in one folder would
    // do no harm: the first line tells them apart.
    let hash = cwd.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, b| {
        (hash ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    });
    let mut name = String::new();
    for c in cwd.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_') {
            name.push(c);
        } else if !name.is_empty() && !name.ends_with('-') {
            name.push('-');
        }
    }
    let shown = name.trim_matches(['-', '.']);
    let shown = &shown[shown.len().saturating_sub(SHOWN)..];
    let shown = shown.trim_start_matches(['-', '.']);
    let dash = if shown.is_empty() { "" } else { "-" };
    format!("{shown}{dash}{hash:016x}")
}
