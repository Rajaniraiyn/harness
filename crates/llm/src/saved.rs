//! A [`Message`] as JSON of our own, for conversations on disk: everything
//! in it comes back as it was.
//!
//! What a provider wrote (tool input, signatures, blocks we do not interpret)
//! is in there as a string, not as JSON inside JSON: only that keeps every
//! byte, line breaks and mistakes included, and never nests too deep to be
//! read again.
//!
//! What this version does not know (a role, a type of block or part) is an
//! error, not a guess: the text it came from is still there for one that does.

use alloc::borrow::Cow;
use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;

use json::{Decode, Encode, Error, Reader, Writer};

use crate::message::{Block, Image, Message, Part, Reply, Stop, ToolResult, Usage};
use crate::{Anthropic, OpenAi, Protocol};

/// `T`, in Base64.
struct Data<T>(T);

impl Encode for Data<&[u8]> {
    fn encode(&self, w: &mut Writer) {
        w.base64("", self.0);
    }
}

impl<'a> Decode<'a> for Data<Vec<u8>> {
    fn decode(r: &mut Reader<'a>) -> Result<Self, Error> {
        let at = *r;
        match json::from_base64(&r.string()?) {
            Some(data) => Ok(Self(data)),
            None => at.fail("expected Base64"),
        }
    }
}

#[derive(Encode, Decode)]
#[json(tag = "type")]
enum Piece<S, D> {
    Text {
        text: S,
    },
    /// With `data` or a `url`. (A `file` beside the conversation can come to
    /// it without a new type.)
    Image {
        media_type: Option<S>,
        data: Option<D>,
        url: Option<S>,
    },
}

impl Encode for Part {
    fn encode(&self, w: &mut Writer) {
        let piece = match self {
            Self::Text(text) => Piece::Text { text: &**text },
            Self::Image(Image::Bytes { media_type, data }) => Piece::Image {
                media_type: Some(*media_type),
                data: Some(Data(&**data)),
                url: None,
            },
            Self::Image(Image::Url(url)) => Piece::Image {
                media_type: None,
                data: None,
                url: Some(&**url),
            },
        };
        piece.encode(w);
    }
}

impl<'a> Decode<'a> for Part {
    fn decode(r: &mut Reader<'a>) -> Result<Self, Error> {
        let at = *r;
        let image = match Piece::<Cow<'a, str>, Data<Vec<u8>>>::decode(r)? {
            Piece::Text { text } => return Ok(Self::Text(text.into_owned())),
            Piece::Image { url: Some(url), .. } => Image::Url(url.into_owned()),
            Piece::Image {
                media_type: Some(media_type),
                data: Some(Data(data)),
                ..
            } => {
                const TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];
                let Some(media_type) = TYPES.into_iter().find(|t| *t == media_type) else {
                    return at.fail("unknown `media_type`");
                };
                let data = data.into();
                Image::Bytes { media_type, data }
            }
            Piece::Image { .. } => return at.fail("an image without `data` or `url`"),
        };
        Ok(Self::Image(image))
    }
}

#[derive(Encode, Decode)]
struct Tokens {
    input: u64,
    #[json(default)]
    cached: u64,
    #[json(default)]
    written: u64,
    /// In seconds, as every provider has it.
    keeps: Option<u64>,
    output: u64,
    cost: Option<u64>,
}

/// `S`: a string, `P`, `B`, `R`: lists of parts, blocks and results.
#[derive(Encode, Decode)]
#[json(tag = "role")]
enum Line<S, P, B, R> {
    User {
        content: P,
    },
    Assistant {
        protocol: S,
        server: S,
        id: S,
        model: S,
        content: B,
        usage: Tokens,
        stop: S,
        /// More on `stop`.
        why: Option<S>,
    },
    Tools {
        results: R,
    },
}

impl Encode for Message {
    fn encode(&self, w: &mut Writer) {
        let line = match self {
            Self::User(parts) => Line::User { content: &**parts },
            Self::Assistant(reply) => {
                let u = reply.usage;
                let (stop, why) = match &reply.stop {
                    Stop::Unfinished => ("unfinished", None),
                    Stop::End => ("end", None),
                    Stop::Tools => ("tools", None),
                    Stop::Length => ("length", None),
                    Stop::Refused(why) => ("refused", Some(&**why)),
                    Stop::Other(why) => ("other", Some(&**why)),
                };
                Line::Assistant {
                    protocol: reply.protocol,
                    server: &*reply.server,
                    id: &*reply.id,
                    model: &*reply.model,
                    content: &*reply.content,
                    usage: Tokens {
                        input: u.input,
                        cached: u.cached,
                        written: u.written,
                        keeps: u.keeps.map(|k| k.as_secs()),
                        output: u.output,
                        cost: u.cost,
                    },
                    stop,
                    why,
                }
            }
            Self::Tools(results) => Line::Tools {
                results: &**results,
            },
        };
        line.encode(w);
    }
}

impl<'a> Decode<'a> for Message {
    fn decode(r: &mut Reader<'a>) -> Result<Self, Error> {
        let at = *r;
        Ok(
            match Line::<String, Vec<Part>, Vec<Block>, Vec<ToolResult>>::decode(r)? {
                Line::User { content } => Self::User(content),
                Line::Tools { results } => Self::from(results),
                Line::Assistant {
                    protocol,
                    server,
                    id,
                    model,
                    content,
                    usage: u,
                    stop,
                    why,
                } => {
                    let why = why.unwrap_or_default();
                    let stop = match &*stop {
                        "unfinished" => Stop::Unfinished,
                        "end" => Stop::End,
                        "tools" => Stop::Tools,
                        "length" => Stop::Length,
                        "refused" => Stop::Refused(why),
                        "other" => Stop::Other(why),
                        _ => return at.fail("unknown `stop`"),
                    };
                    // Of a protocol this version does not have, what it says
                    // goes to other servers all the same: it needs no name.
                    let known = [Anthropic.about().name, OpenAi.about().name];
                    let known = known.into_iter().find(|name| *name == protocol);
                    Self::from(Reply {
                        protocol: known.unwrap_or_default(),
                        server,
                        id,
                        model,
                        content,
                        usage: Usage {
                            input: u.input,
                            cached: u.cached,
                            written: u.written,
                            keeps: u.keeps.map(Duration::from_secs),
                            output: u.output,
                            cost: u.cost,
                        },
                        stop,
                    })
                }
            },
        )
    }
}
