//! serde glue for the conversation's foreign types, behind the `serde` feature.
//!
//! `Text` and `Bytes` live in `net`, so they cannot implement serde's traits here; the
//! conversation types name these `with` modules instead. Hand-written beats a `serde` feature
//! on `net`: no manifest edge, and nothing is compiled into a build that does not ask for it.
//! Text travels as a string, bytes as serde bytes.

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::agent::{Bytes, RawJson, Text};

/// `Text` as a string.
pub(super) mod text {
    use super::{Deserialize, Deserializer, Serializer, Text};

    pub(crate) fn serialize<S: Serializer>(text: &Text, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(text)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Text, D::Error> {
        String::deserialize(deserializer).map(Text::from)
    }
}

/// `Option<Text>` as an optional string.
pub(super) mod opt_text {
    use super::{Deserialize, Deserializer, Serialize, Serializer, Text};

    #[expect(clippy::ref_option, reason = "the signature serde(with) calls")]
    pub(crate) fn serialize<S: Serializer>(
        text: &Option<Text>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        text.as_deref().serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Text>, D::Error> {
        Option::<String>::deserialize(deserializer).map(|s| s.map(Text::from))
    }
}

/// `Bytes` as serde bytes (a sequence of numbers in self-describing text formats).
pub(super) mod bytes {
    use super::{Bytes, Deserializer, Serializer, de};

    pub(crate) fn serialize<S: Serializer>(
        bytes: &Bytes,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(bytes)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Bytes, D::Error> {
        struct Visitor;

        impl<'de> de::Visitor<'de> for Visitor {
            type Value = Bytes;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("bytes")
            }

            fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<Bytes, E> {
                Ok(Bytes::copy_from_slice(v))
            }

            fn visit_byte_buf<E: de::Error>(self, v: Vec<u8>) -> Result<Bytes, E> {
                Ok(Bytes::from(v))
            }

            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Bytes, A::Error> {
                let mut bytes = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(1 << 16));
                while let Some(byte) = seq.next_element()? {
                    bytes.push(byte);
                }
                Ok(Bytes::from(bytes))
            }
        }

        deserializer.deserialize_bytes(Visitor)
    }
}

impl Serialize for RawJson {
    /// As the JSON text, a string.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for RawJson {
    /// From the JSON text, validated.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .try_into()
            .map_err(de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use crate::agent::{
        Bytes, CallId, Content, Conversation, Message, RawJson, Role, Text, ToolCall, ToolResult,
    };

    fn conversation() -> Conversation {
        let mut assistant = Message::assistant("sure");
        assistant.content.push(Content::Thinking {
            text: Text::from_static("hmm"),
            signature: Some(Text::from_static("sig")),
        });
        assistant.content.push(Content::Thinking {
            text: Text::from_static("unsigned"),
            signature: None,
        });
        assistant
            .content
            .push(Content::RedactedThinking(Text::from_static("opaque")));
        assistant.content.push(Content::ToolCall(ToolCall {
            id: CallId::new("toolu_1"),
            name: Text::from_static("read"),
            input: RawJson::from_static(r#"{"path": "a\"b"}"#),
        }));
        let results = Message {
            role: Role::User,
            content: vec![
                Content::ToolResult(ToolResult {
                    id: CallId::new("toolu_1"),
                    output: Text::from_static("line\n\u{1f600}"),
                    is_error: true,
                    truncated: true,
                }),
                Content::File {
                    path: "a.png".into(),
                    bytes: Bytes::from_static(&[0, 1, 255]),
                    media: Text::from_static("image/png"),
                },
            ],
        };
        let mut conversation = Conversation::new("system");
        conversation.extend([Message::user("hi"), assistant, results]);
        conversation
    }

    #[test]
    fn a_conversation_round_trips_through_json() {
        let before = conversation();
        let json = serde_json::to_string(&before).unwrap();
        assert!(json.contains(r#""system":"system""#), "{json}");
        let after: Conversation = serde_json::from_str(&json).unwrap();
        assert_eq!(after, before);
    }

    #[test]
    fn invalid_tool_input_is_refused_on_the_way_in() {
        let json = serde_json::to_string(&conversation()).unwrap();
        let broken = json.replace(r#"{\"path\""#, r#"{\"path"#);
        assert_ne!(broken, json);
        assert!(serde_json::from_str::<Conversation>(&broken).is_err());
    }
}
