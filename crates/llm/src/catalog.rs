//! What is known of the models: how much they read and write, how hard they
//! can be asked to think, whether they see, what they cost.
//!
//! The table comes from models.dev (`mise run models`); no API tells all of
//! it. What a provider's own list of models says comes first
//! ([`Provider::fill`](crate::Provider::fill)), and what is in neither is not
//! known, rather than guessed.

#[cfg(any(test, feature = "testing"))]
pub(crate) mod compile;
mod table;

use core::fmt;

use table::{MODELS, NUMBERS};

/// What is known of a model at a server; `None`: nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    /// The most tokens it reads and writes together.
    pub window: Option<u64>,
    /// The most tokens it reads, if that is less.
    pub input: Option<u64>,
    /// The most tokens it generates.
    pub max_output: Option<u64>,
    /// How hard it can be asked to think.
    pub efforts: Option<Efforts>,
    /// Whether it sees pictures.
    pub images: Option<bool>,
    /// What it costs at this server (elsewhere it may cost something else).
    pub price: Option<Price>,
}

/// Levels of effort ([`Prompt::effort`](crate::Prompt::effort)); may be none.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Efforts(pub(crate) u8);

/// Least first: a bit for each.
const LEVELS: &str = "none minimal low medium high xhigh max";

impl Efforts {
    /// Their names, least first.
    pub fn names(self) -> impl Iterator<Item = &'static str> {
        let levels = LEVELS.split(' ').enumerate();
        levels.filter_map(move |(i, name)| (self.0 >> i & 1 == 1).then_some(name))
    }
}

impl fmt::Debug for Efforts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.names()).finish()
    }
}

/// What tokens cost.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Price {
    /// For most requests.
    pub rates: Rates,
    /// For all tokens of a request with a long prompt.
    pub long: Option<Long>,
}

/// What requests with long prompts cost instead.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Long {
    /// Prompts of more tokens than this, cached ones included.
    pub over: u64,
    /// What they cost.
    pub rates: Rates,
}

/// Billionths of a dollar for a token (thousandths of one for a million).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rates {
    /// An input token in no cache.
    pub input: u64,
    /// One read from the cache.
    pub cached: u64,
    /// One written to the cache.
    pub written: u64,
    /// An output token.
    pub output: u64,
}

/// The servers with facts, and prices, of their own: number 1 and up.
const HOSTS: &str = "api.anthropic.com api.openai.com api.grok.com api.deepseek.com \
                     api.minimax.io api.moonshot.ai api.z.ai";

/// The number of the server at the URL `base`; 0: any other.
fn server(base: &str) -> u8 {
    let host = base.strip_prefix("https://").unwrap_or_default();
    let host = host.split('/').next().unwrap_or_default();
    let at = HOSTS.split(' ').position(|h| h.eq_ignore_ascii_case(host));
    at.map_or(0, |at| at as u8 + 1)
}

/// What is known of `model` at the server at `base`.
pub(crate) fn facts(base: &str, model: &str) -> Facts {
    let table = Table {
        models: &MODELS,
        numbers: &NUMBERS,
    };
    table.facts(base, model)
}

/// All models, sorted, one after the other. Each begins with how many bytes
/// of its id are those of the one before and how many follow, and those;
/// then [`PRICED`] and so on with the server's number, the efforts (the
/// eighth bit: known), and numbers: window, input, output; the rates; those
/// for long prompts, and which ones are.
#[derive(Clone, Copy)]
pub(crate) struct Table<'a> {
    pub(crate) models: &'a [u8],
    /// What a number in `models` stands for, from 1 on; 0 is unknown.
    pub(crate) numbers: &'a [u32],
}

/// It has a price,
const PRICED: u8 = 0x80;
/// and another one for long prompts.
const LONG: u8 = 0x40;
/// It sees pictures;
const SEES: u8 = 0x20;
/// it does not.
const BLIND: u8 = 0x10;
/// Which server's it is; 0: what most servers say.
const SERVER: u8 = 0x0f;

impl Table<'_> {
    /// What is known of `model` at the server at `base`. The id may have a
    /// vendor in front and a date behind; `.` is as good as `-`.
    pub(crate) fn facts(&self, base: &str, model: &str) -> Facts {
        let here = server(base);
        let id = model.rsplit('/').next().unwrap_or_default().as_bytes();
        let mut found = None;
        let mut own = false;
        // How much of `id` the entry begins with.
        let mut same = 0;
        let mut rest = self.models;
        while !rest.is_empty() {
            let (shared, len) = (usize::from(byte(&mut rest)), usize::from(byte(&mut rest)));
            let (more, after) = rest.split_at(len.min(rest.len()));
            rest = after;
            if shared <= same {
                let pairs = more.iter().zip(&id[shared..]);
                same = shared + pairs.take_while(|&(&a, &b)| a == plain(b)).count();
            }
            let head = byte(&mut rest);
            let entry = rest;
            skip(head, &mut rest);
            // (The longest id comes last, and behind the others' the server's.)
            let known = head & SERVER;
            if same == shared + len && (known == here || known == 0 && !own) && is_date(&id[same..])
            {
                (found, own) = (Some((head, entry)), known != 0);
            }
        }
        found.map_or_else(Facts::default, |(head, entry)| self.entry(head, entry))
    }

    /// What an entry says behind its id and `head`.
    fn entry(&self, head: u8, mut rest: &[u8]) -> Facts {
        let efforts = byte(&mut rest);
        let mut next = || {
            self.numbers
                .get(number(&mut rest).checked_sub(1)?)
                .map(|&n| n.into())
        };
        let (window, input, max_output) = (next(), next(), next());
        let mut rates = || Rates {
            input: next().unwrap_or(0),
            cached: next().unwrap_or(0),
            written: next().unwrap_or(0),
            output: next().unwrap_or(0),
        };
        let price = (head & PRICED != 0).then(&mut rates);
        let long = (head & LONG != 0).then(&mut rates);
        Facts {
            window,
            input,
            max_output,
            efforts: (efforts & 0x80 != 0).then_some(Efforts(efforts & 0x7f)),
            images: (head & (SEES | BLIND) != 0).then_some(head & SEES != 0),
            price: price.map(|rates| Price {
                rates,
                long: long.map(|rates| Long {
                    over: next().unwrap_or(0),
                    rates,
                }),
            }),
        }
    }
}

/// Which one of [`Table::numbers`]: one byte or two.
#[inline(never)] // (An entry has up to twelve.)
fn number(rest: &mut &[u8]) -> usize {
    let at = usize::from(byte(rest));
    if at < 0x80 {
        return at;
    }
    (at & 0x7f) << 8 | usize::from(byte(rest))
}

/// Pass over an entry's efforts and numbers.
fn skip(head: u8, rest: &mut &[u8]) {
    byte(rest);
    let rates = 4 * usize::from(head & PRICED != 0) + 5 * usize::from(head & LONG != 0);
    for _ in 0..3 + rates {
        number(rest);
    }
}

fn byte(rest: &mut &[u8]) -> u8 {
    let Some((&first, after)) = rest.split_first() else {
        return 0;
    };
    *rest = after;
    first
}

/// A byte of an id as the table has it.
fn plain(b: u8) -> u8 {
    if b == b'.' {
        b'-'
    } else {
        b.to_ascii_lowercase()
    }
}

/// Nothing, or the date behind an id: `-20260105`, `-2026-01-05`.
fn is_date(rest: &[u8]) -> bool {
    rest.is_empty()
        || rest.starts_with(b"-20")
            && matches!(rest.len(), 9 | 11)
            && rest.iter().all(|b| b.is_ascii_digit() || *b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Model, Provider};

    /// The ids in the table, and whose they are.
    fn ids() -> Vec<(String, u8)> {
        let (mut ids, mut id, mut rest) = (Vec::new(), Vec::new(), &MODELS[..]);
        while !rest.is_empty() {
            let (shared, len) = (byte(&mut rest).into(), byte(&mut rest).into());
            id.truncate(shared);
            id.extend(&rest[..len]);
            rest = &rest[len..];
            let head = byte(&mut rest);
            skip(head, &mut rest);
            ids.push((String::from_utf8(id.clone()).unwrap(), head & SERVER));
        }
        ids
    }

    #[test]
    fn every_model_is_found() {
        let ids = ids();
        assert!(ids.is_sorted() && ids.len() > 100, "{}", ids.len());
        let step = if cfg!(miri) { 97 } else { 1 };
        for (id, at) in ids.into_iter().step_by(step) {
            let host = usize::from(at).checked_sub(1);
            let host = host.map_or("gateway.test", |at| HOSTS.split(' ').nth(at).unwrap());
            let base = format!("https://{host}/v1");
            let known = facts(&base, &id);
            let window = known.window.unwrap();
            assert!(known.input.is_none_or(|n| n < window), "{id}");
            assert!(known.max_output.is_some_and(|n| n <= window), "{id}");
            assert!(at != 0 || known.price.is_none(), "{id}");
            assert_eq!(facts(&base, &format!("vendor/{id}")), known);
            assert_eq!(facts(&base, &id.to_uppercase()), known);
            assert_eq!(facts(&base, &format!("{id}-20260105")), known);
            assert_eq!(facts(&base, &format!("{id}-2026-01-05")), known);
            for other in ["-20b", "-2026-new", "-20260105-x", "~"] {
                assert_eq!(facts(&base, &format!("{id}{other}")), Facts::default());
            }
        }
    }

    #[test]
    fn a_price_is_that_servers_own() {
        let price = |base: &str| facts(base, "claude-opus-5-6").price;
        assert!(price("https://api.anthropic.com").is_some());
        assert!(price("https://API.anthropic.com/v1").is_some());
        for base in [
            "",
            "api.anthropic.com",
            "http://api.anthropic.com",
            "https://api.anthropic.com:8443",
            "https://api.anthropic.com@other.test",
            "https://api.anthropic.com.other.test",
            "https://other.test/api.anthropic.com",
            "https://openrouter.ai/api/v1",
            "https://api.openai.com/v1",
        ] {
            assert_eq!(price(base), None, "{base}");
        }
        // The rest is the same everywhere.
        let known = facts("https://openrouter.ai/api/v1", "anthropic/claude-opus-5.6");
        assert_eq!(known.window, Some(1_000_000));
        assert_eq!(known.efforts.unwrap().names().count(), 5);
        assert_eq!(known.images, Some(true));
    }

    /// What the server says of a model comes first.
    #[test]
    fn lists_are_filled_in() {
        let filled = |id: &str, max_output, window| {
            let mut model = Model {
                id: id.into(),
                max_output,
                window,
                ..Model::default()
            };
            Provider::openai("k").fill(&mut model);
            (model.max_output, model.window)
        };
        assert_eq!(filled("other", None, None), (None, None));
        assert_eq!(filled("other", Some(1), Some(2)), (Some(1), Some(2)));
        assert_eq!(filled("gpt-4o", None, None), (Some(16_384), Some(128_000)));
        assert_eq!(filled("gpt-4o", Some(1), Some(2)), (Some(1), Some(2)));
        let reads = Some(272_000);
        assert_eq!(filled("gpt-5.2", None, None), (Some(128_000), reads));
        assert_eq!(filled("gpt-5.2", None, Some(400_000)).1, reads);
    }

    /// An effort goes along where it is known, or likely, to be taken.
    #[test]
    fn who_takes_which_effort() {
        let to = Provider::openai("k");
        assert!(to.takes("gpt-6-sol", "none") && !to.takes("gpt-6.2-sol", "none"));
        assert!(to.takes("gpt-5.2", "xhigh") && !to.takes("gpt-5.2", "max"));
        assert!(to.takes("gpt-9", "max") && !to.takes("gpt-4o", "low"));
        assert!(!to.takes("llama", "low"));
    }

    /// No id, no address and no table make it panic.
    #[test]
    fn anything_goes() {
        bolero::check!()
            .with_type::<(String, Vec<u8>, Vec<u32>, u8)>()
            .for_each(|(id, models, numbers, at)| {
                let base = HOSTS.split(' ').nth(usize::from(*at % 8));
                let base = base.map_or_else(|| id.clone(), |h| format!("https://{h}"));
                facts(&base, id);
                Table { models, numbers }.facts(&base, id);
            });
    }
}
