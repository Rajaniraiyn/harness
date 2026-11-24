//! Reads the built-in tool schemas from validated JSON.

use super::{RawJson, ToolOutcome};

pub(super) fn failure(message: impl Into<super::Text>) -> ToolOutcome {
    ToolOutcome {
        output: message.into(),
        is_error: true,
        truncated: false,
    }
}

pub(super) struct Input<'a>(&'a str);

impl<'a> Input<'a> {
    pub(super) fn object(
        input: &'a RawJson,
        mut field: impl FnMut(&str, &mut Self) -> Option<()>,
    ) -> Option<()> {
        let mut reader = Self(input.as_str());
        reader.eat('{').then_some(())?;
        if !reader.eat('}') {
            loop {
                let key = reader.string()?;
                reader.eat(':').then_some(())?;
                field(&key, &mut reader)?;
                if !reader.eat(',') {
                    break;
                }
            }
            reader.eat('}').then_some(())?;
        }
        reader.0.trim_ascii().is_empty().then_some(())
    }

    #[cfg(feature = "shell")]
    pub(super) fn strings(&mut self) -> Option<Vec<String>> {
        self.eat('[').then_some(())?;
        let mut items = Vec::new();
        if !self.eat(']') {
            loop {
                items.push(self.string()?);
                if !self.eat(',') {
                    break;
                }
            }
            self.eat(']').then_some(())?;
        }
        Some(items)
    }

    pub(super) fn string(&mut self) -> Option<String> {
        self.eat('"').then_some(())?;
        let mut value = String::new();
        loop {
            let end = self.0.find(['"', '\\'])?;
            value.push_str(&self.0[..end]);
            let (marker, rest) = self.0.get(end..)?.split_at(1);
            self.0 = rest;
            if marker == "\"" {
                return Some(value);
            }
            let escape = self.0.chars().next()?;
            self.0 = self.0.get(escape.len_utf8()..)?;
            value.push(match escape {
                '"' | '\\' | '/' => escape,
                'b' => '\u{8}',
                'f' => '\u{c}',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'u' => self.unicode()?,
                _ => return None,
            });
        }
    }

    fn eat(&mut self, token: char) -> bool {
        self.0 = self.0.trim_ascii_start();
        if let Some(rest) = self.0.strip_prefix(token) {
            self.0 = rest;
            true
        } else {
            false
        }
    }

    fn hex4(&mut self) -> Option<u32> {
        let digits = self.0.get(..4)?;
        self.0 = self.0.get(4..)?;
        u32::from_str_radix(digits, 16).ok()
    }

    fn unicode(&mut self) -> Option<char> {
        let high = self.hex4()?;
        if let 0xd800..=0xdbff = high {
            self.0 = self.0.strip_prefix("\\u")?;
            let low = self.hex4()?;
            char::from_u32(0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00))
        } else {
            char::from_u32(high)
        }
    }
}
