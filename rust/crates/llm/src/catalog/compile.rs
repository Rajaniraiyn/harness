//! The table, from what models.dev knows (`mise run models`).
//!
//! That is a download, which anybody can propose changes to: whatever looks
//! wrong for one of our servers is an error, not a guess, and the table says
//! in words what is in it, so that a change can be reviewed.
//!
//! A model at a server without entries of its own has the facts most servers
//! give it. Hundreds serve the same models, a few of them badly or with a
//! typing error, so a limit is what three in four of them grant at least; an
//! effort counts if most know it, and pictures if three in four agree.

use alloc::borrow::{Cow, ToOwned as _};
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString as _};
use alloc::vec::Vec;
use core::fmt::Write as _;

use json::{Decode, Raw, Reader};

use super::{BLIND, Efforts, Facts, LEVELS, LONG, Long, PRICED, Price, Rates, SEES, Table};
use super::{is_date, plain};
use crate::vendor::{MOONSHOT, VENDORS, server};

/// Our servers, by their numbers from 1 on: what models.dev calls them, and
/// the URL they are at.
const SERVERS: [(&str, &str); 7] = {
    let mut all = [("", ""); 7];
    let mut i = 0;
    while i < VENDORS.len() {
        let v = &VENDORS[i];
        if v.nth > 0 {
            let name = if v.nth == MOONSHOT {
                "moonshotai"
            } else {
                v.name
            };
            all[v.nth as usize - 1] = (name, v.base);
        }
        i += 1;
    }
    all
};

/// Models it does not have, and those they are like in every respect
/// (platform.claude.com/docs/en/about-claude/pricing, 2026-12-23).
const MISSING: [(&str, &str, &str); 3] = [
    ("anthropic", "claude-mythos-5-2", "claude-fable-5-2"),
    ("anthropic", "claude-mythos-5-1", "claude-fable-5-1"),
    ("anthropic", "claude-mythos-5", "claude-fable-5"),
];

/// Models (all that begin so) whose price is another one at other times of
/// the day (api-docs.deepseek.com/quick_start/pricing, 2026-12-23).
const UNSTEADY: [(&str, &str); 2] = [("deepseek", "deepseek-"), ("minimax", "deepseek-")];

/// Models whose effort only goes with a budget for thinking, which we do not
/// send.
const BUDGETED: [(&str, &str); 1] = [("anthropic", "claude-opus-4-5")];

/// How many servers have to know a model for it to be in the table.
const KNOWN: usize = 8;
/// A sane number of servers in the download,
const MIN_SERVERS: usize = 100;
/// of models in the table,
const MODELS: core::ops::RangeInclusive<usize> = 100..=600;
/// and its largest size in bytes.
const MAX_SIZE: usize = 12 << 10;
/// Sane limits of a model, in tokens.
const LIMITS: core::ops::RangeInclusive<u64> = 1_000..=16_000_000;
/// The highest price: 1000 dollars for a million tokens.
const MAX_PRICE: u64 = 1_000_000;

type Result<T> = core::result::Result<T, String>;

/// The members of an object that is a map.
struct Map<T>(BTreeMap<String, T>);

impl<'a, T: Decode<'a>> Decode<'a> for Map<T> {
    fn decode(r: &mut Reader<'a>) -> core::result::Result<Self, json::Error> {
        let mut map = BTreeMap::new();
        r.open(b'{')?;
        while let Some(key) = r.key()? {
            if map.insert(key.into_owned(), T::decode(r)?).is_some() {
                return r.fail("the same key twice");
            }
        }
        Ok(Self(map))
    }
}

#[derive(Decode)]
struct Server<'a> {
    models: Map<Model<'a>>,
}

#[derive(Decode)]
struct Model<'a> {
    id: Cow<'a, str>,
    #[json(default)]
    reasoning: bool,
    reasoning_options: Option<Vec<Thinking<'a>>>,
    #[json(default)]
    tool_call: bool,
    modalities: Modalities<'a>,
    limit: Limit,
    cost: Option<Cost<'a>>,
}

#[derive(Decode)]
struct Thinking<'a> {
    #[json(name = "type")]
    kind: Cow<'a, str>,
    values: Option<Vec<Option<Cow<'a, str>>>>,
}

#[derive(Decode)]
struct Modalities<'a> {
    input: Vec<Cow<'a, str>>,
    output: Vec<Cow<'a, str>>,
}

#[derive(Clone, Copy, Decode)]
struct Limit {
    context: u64,
    input: Option<u64>,
    output: u64,
}

/// Dollars for a million tokens.
#[derive(Decode)]
struct Cost<'a> {
    input: Raw<'a>,
    output: Raw<'a>,
    cache_read: Option<Raw<'a>>,
    cache_write: Option<Raw<'a>>,
    tiers: Option<Vec<Raw<'a>>>,
}

#[derive(Decode)]
struct Tier<'a> {
    #[json(name = "type")]
    kind: Cow<'a, str>,
    size: u64,
}

#[derive(Decode)]
struct Tiered<'a> {
    tier: Tier<'a>,
}

impl Model<'_> {
    /// It can work for us: it writes text and calls tools.
    fn is_agent(&self) -> bool {
        self.tool_call && self.modalities.output.iter().any(|m| m == "text")
    }

    fn sees(&self) -> bool {
        self.modalities.input.iter().any(|m| m == "image")
    }

    /// The efforts it takes, and one that is none of ours.
    fn efforts(&self) -> (Option<Efforts>, Option<&str>) {
        let Some(options) = &self.reasoning_options else {
            return ((!self.reasoning).then_some(Efforts(0)), None);
        };
        let of_effort = options.iter().filter(|o| o.kind == "effort");
        let values = of_effort.flat_map(|o| o.values.iter().flatten().flatten());
        let (mut efforts, mut odd) = (0, None);
        for value in values {
            match LEVELS.split(' ').position(|l| l == value) {
                Some(level) => efforts |= 1 << level,
                None => odd = Some(&**value),
            }
        }
        (Some(Efforts(efforts)), odd)
    }

    /// The facts at one of our servers.
    fn facts(&self) -> Result<Facts> {
        let limit = self.limit;
        let input = limit.input.filter(|&n| n != limit.context);
        let sane = LIMITS.contains(&limit.context)
            && input.is_none_or(|n| LIMITS.contains(&n) && n < limit.context)
            && (1..=limit.context).contains(&limit.output);
        if !sane {
            return Err("limits that make no sense".to_owned());
        }
        let (efforts, odd) = self.efforts();
        if let Some(odd) = odd {
            return Err(format!("an unknown effort, {odd:?}"));
        }
        Ok(Facts {
            window: Some(limit.context),
            input,
            max_output: Some(limit.output),
            efforts,
            images: Some(self.sees()),
            price: self.cost.as_ref().map(Cost::price).transpose()?,
        })
    }
}

impl Cost<'_> {
    fn price(&self) -> Result<Price> {
        let rates = self.rates()?;
        let long = match self.tiers.as_deref().unwrap_or_default() {
            [] => None,
            [tier] => {
                let wrong = |e: json::Error| e.to_string();
                let Tiered { tier: from } = tier.decode().map_err(wrong)?;
                let more = tier.decode::<Cost<'_>>().map_err(wrong)?.rates()?;
                let sane = from.kind == "context"
                    && LIMITS.contains(&from.size)
                    && more.input >= rates.input
                    && more.cached >= rates.cached
                    && more.written >= rates.written
                    && more.output >= rates.output;
                if !sane {
                    return Err("a price for long prompts that makes no sense".to_owned());
                }
                Some(Long {
                    over: from.size,
                    rates: more,
                })
            }
            _ => return Err("more than two prices".to_owned()),
        };
        Ok(Price { rates, long })
    }

    fn rates(&self) -> Result<Rates> {
        let input = thousandths(self.input.text())?;
        let or_input = |raw: &Option<Raw<'_>>| raw.map_or(Ok(input), |r| thousandths(r.text()));
        let rates = Rates {
            input,
            // Nothing said: no discount.
            cached: or_input(&self.cache_read)?,
            // Where writing costs nothing, the tokens still do.
            written: or_input(&self.cache_write)?.max(input),
            output: thousandths(self.output.text())?,
        };
        let sane = rates.cached <= input
            && rates.written <= input * 2
            && (input == 0) == (rates.output == 0)
            && rates.output <= MAX_PRICE;
        if sane {
            Ok(rates)
        } else {
            Err("prices that make no sense".to_owned())
        }
    }
}

/// `0.125` as 125. Finer prices are an error, not rounded.
fn thousandths(number: &str) -> Result<u64> {
    let (whole, part) = number.split_once('.').unwrap_or((number, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let part = part.trim_end_matches('0');
    if part.len() > 3 || !digits(part) || !digits(whole) {
        return Err(format!("no price in thousandths of a dollar: {number}"));
    }
    let n = format!("{whole}{part:0<3}").parse().ok();
    n.filter(|&n| n <= MAX_PRICE)
        .ok_or_else(|| format!("no price: {number}"))
}

/// What most servers say of a model.
fn agreed(servers: &[&Model<'_>]) -> Facts {
    let granted = |limit: &dyn Fn(Limit) -> u64| {
        let mut all: Vec<u64> = servers.iter().map(|m| limit(m.limit)).collect();
        all.retain(|n| LIMITS.contains(n));
        all.sort_unstable();
        all.get(all.len() / 4).copied()
    };
    let window = granted(&|l| l.context);
    let input = granted(&|l| l.input.unwrap_or(l.context));
    let said: Vec<Efforts> = servers.iter().filter_map(|m| m.efforts().0).collect();
    let most = |bit: &u8| said.iter().filter(|e| e.0 & bit != 0).count() * 2 > said.len();
    let efforts = (0..7).map(|level| 1 << level).filter(most).sum();
    let see = servers.iter().filter(|m| m.sees()).count() * 4;
    let images = match servers.len() {
        n if see >= n * 3 => Some(true),
        n if see <= n => Some(false),
        _ => None,
    };
    Facts {
        window,
        input: input.filter(|&n| window.is_some_and(|w| n < w)),
        max_output: granted(&|l| l.output),
        efforts: (!said.is_empty()).then_some(Efforts(efforts)),
        images,
        price: None,
    }
}

/// An id as the table has it: without the vendor, and in one spelling.
fn bare(id: &str) -> Result<String> {
    let last = id.rsplit('/').next().unwrap_or_default();
    let bare: String = last.bytes().map(|b| char::from(plain(b))).collect();
    let fine = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_:@+".contains(&b);
    if bare.is_empty() || bare.len() > 64 || !bare.bytes().all(fine) {
        return Err("not an id".to_owned());
    }
    Ok(bare)
}

/// The facts by id and server (its place in [`SERVERS`], from 1 on; 0: what
/// most say), in the order of the table.
type Entries = BTreeMap<(String, usize), Facts>;

fn entries(text: &str) -> Result<Entries> {
    let Map(servers) = json::decode::<Map<Server<'_>>>(text).map_err(|e| e.to_string())?;
    if servers.len() < MIN_SERVERS {
        return Err(format!("only {} servers", servers.len()));
    }
    let mut entries = Entries::new();
    let mut all: BTreeMap<String, Vec<&Model<'_>>> = BTreeMap::new();
    for (name, server) in &servers {
        let at = SERVERS.iter().position(|s| s.0 == name);
        // (A server may have a model under several names: one vote.)
        let mut votes = BTreeMap::new();
        for model in server.models.0.values().filter(|m| m.is_agent()) {
            let id = match bare(&model.id) {
                Ok(id) => id,
                Err(_) if at.is_none() => continue,
                Err(e) => return Err(format!("{name}: {:?}: {e}", model.id)),
            };
            if let Some(at) = at {
                let facts = model.facts();
                let facts = facts.map_err(|e| format!("{name}: {id}: {e}"))?;
                if entries.insert((id.clone(), at + 1), facts).is_some() {
                    return Err(format!("{name}: {id}: twice"));
                }
            }
            votes.entry(id).or_insert(model);
        }
        for (id, model) in votes {
            all.entry(id).or_default().push(model);
        }
    }
    // (`auto` is another model everywhere.)
    all.retain(|id, servers| servers.len() >= KNOWN && id != "auto");
    entries.extend(all.into_iter().map(|(id, s)| ((id, 0), agreed(&s))));
    correct(&mut entries)?;
    // What is known without its date is not needed with it.
    let whole = entries.clone();
    entries.retain(|(id, at), facts| {
        let mut shorter = whole.range((String::new(), 0)..(id.clone(), 0));
        !shorter.any(|((base, a), f)| {
            let date = id.strip_prefix(&**base);
            (a, f) == (at, facts) && date.is_some_and(|d| is_date(d.as_bytes()))
        })
    });
    Ok(entries)
}

/// Apply what the vendors' own pages say otherwise. A correction that has
/// nothing to correct is an error, too: it can go.
fn correct(entries: &mut Entries) -> Result<()> {
    let number = |name| {
        SERVERS
            .iter()
            .position(|s| s.0 == name)
            .map_or(0, |at| at + 1)
    };
    for (at, id, like) in MISSING {
        let like = entries.get(&(like.to_owned(), number(at))).copied();
        let like = like.ok_or_else(|| format!("{at}: nothing {id} is like"))?;
        if entries.insert((id.to_owned(), number(at)), like).is_some() {
            return Err(format!("{at}: {id} is no longer missing"));
        }
    }
    for (at, prefix) in UNSTEADY {
        let mut of_these = entries.iter_mut().filter(|((id, server), facts)| {
            *server == number(at) && id.starts_with(prefix) && facts.price.is_some()
        });
        let first = of_these.next();
        first
            .ok_or_else(|| format!("{at}: no price of {prefix}"))?
            .1
            .price = None;
        of_these.for_each(|(_, facts)| facts.price = None);
    }
    for (at, id) in BUDGETED {
        let facts = entries.iter_mut().filter(|((name, server), _)| {
            let date = name.strip_prefix(id);
            *server == number(at) && date.is_some_and(|d| is_date(d.as_bytes()))
        });
        let known = facts.filter_map(|(_, facts)| facts.efforts.replace(Efforts(0)));
        if known.filter(|e| *e != Efforts(0)).count() == 0 {
            return Err(format!("{at}: no effort of {id}"));
        }
    }
    Ok(())
}

/// Every number in `facts`, in the order of the table.
fn numbers(facts: &Facts) -> Vec<Option<u64>> {
    let mut all = [facts.window, facts.input, facts.max_output].to_vec();
    let mut add = |r: Rates| all.extend([r.input, r.cached, r.written, r.output].map(Some));
    if let Some(price) = facts.price {
        add(price.rates);
        if let Some(long) = price.long {
            add(long.rates);
            all.push(Some(long.over));
        }
    }
    all
}

/// Entries of the table: in words, and in bytes.
type Lines = Vec<(String, Vec<u8>)>;

/// The table's entries and its numbers.
fn encode(entries: &Entries) -> Result<(Lines, Vec<u32>)> {
    // The most frequent ones first: they take one byte.
    let mut often: BTreeMap<u64, usize> = BTreeMap::new();
    for n in entries.values().flat_map(numbers).flatten() {
        *often.entry(n).or_default() += 1;
    }
    let mut known: Vec<u64> = often.keys().copied().collect();
    known.sort_by_key(|n| core::cmp::Reverse(often[n]));
    if known.len() >= 1 << 15 {
        return Err("too many different numbers".to_owned());
    }

    let mut lines = Vec::new();
    let mut before = "";
    for ((id, at), facts) in entries {
        let pairs = id.bytes().zip(before.bytes());
        let shared = pairs.take_while(|(a, b)| a == b).count();
        let more = &id.as_bytes()[shared..];
        let mut line = [shared as u8, more.len() as u8].to_vec();
        line.extend(more);
        let long = facts.price.and_then(|p| p.long);
        line.push(
            *at as u8
                | if facts.price.is_some() { PRICED } else { 0 }
                | if long.is_some() { LONG } else { 0 }
                | facts
                    .images
                    .map_or(0, |sees| if sees { SEES } else { BLIND }),
        );
        line.push(facts.efforts.map_or(0, |e| e.0 | 0x80));
        for n in numbers(facts) {
            let place = |n| known.iter().position(|&k| k == n).map_or(0, |at| at + 1);
            match n.map_or(0, place) {
                short @ ..0x80 => line.push(short as u8),
                long => line.extend([(long >> 8) as u8 | 0x80, long as u8]),
            }
        }
        lines.push((words(id, *at, facts), line));
        before = id;
    }
    let small = |n: u64| u32::try_from(n).map_err(|e| e.to_string());
    let known: Result<Vec<u32>> = known.into_iter().map(small).collect();
    Ok((lines, known?))
}

/// An entry for people.
fn words(id: &str, at: usize, facts: &Facts) -> String {
    let place = at.checked_sub(1).map_or("", |at| SERVERS[at].0);
    let mut s = format!("{place}/{id}:");
    let mut add = |what: &str, n: Option<u64>| {
        if let Some(n) = n {
            let _ = write!(s, " {what} {n}");
        }
    };
    add("window", facts.window);
    add("input", facts.input);
    add("output", facts.max_output);
    if let Some(efforts) = facts.efforts {
        let _ = write!(s, " efforts {efforts:?}");
    }
    if let Some(sees) = facts.images {
        s.push_str(if sees { " images" } else { " no images" });
    }
    if let Some(Price { rates, long }) = facts.price {
        let _ = write!(s, " {}", costs(rates));
        if let Some(Long { over, rates }) = long {
            let _ = write!(s, ", over {over} {}", costs(rates));
        }
    }
    s
}

fn costs(r: Rates) -> String {
    let Rates {
        input,
        cached,
        written,
        output,
    } = r;
    format!("costs {input}/{cached}/{written}/{output}")
}

/// `table.rs` from models.dev's `api.json`.
///
/// # Errors
/// The text is not what it was, or has values that make no sense.
pub fn compile(text: &str) -> Result<String> {
    let entries = entries(text)?;
    let (lines, numbers) = encode(&entries)?;
    let bytes: Vec<u8> = lines.iter().flat_map(|l| &l.1).copied().collect();
    if !MODELS.contains(&lines.len()) || bytes.len() + 4 * numbers.len() > MAX_SIZE {
        let size = bytes.len() + 4 * numbers.len();
        return Err(format!("{} models in {size} bytes", lines.len()));
    }
    // What is read from it is what went in.
    let table = Table {
        models: &bytes,
        numbers: &numbers,
    };
    for ((id, at), facts) in &entries {
        let base = at.checked_sub(1).map_or("", |at| SERVERS[at].1);
        if usize::from(server(base)) != *at || table.facts(base, id) != *facts {
            return Err(format!("{id} is not read as it was written"));
        }
    }

    let mut out = "//! Written by `mise run models` from <https://models.dev/api.json>.\n\
                   //!\n\
                   //! `server/id`, or `/id` for all other servers; tokens; what a million input,\n\
                   //! cached, written and output tokens cost, in thousandths of a dollar.\n\n\
                   #[rustfmt::skip]\n"
        .to_owned();
    let _ = write!(
        out,
        "pub(super) static NUMBERS: [u32; {}] = [",
        numbers.len()
    );
    for (i, n) in numbers.iter().enumerate() {
        let _ = write!(
            out,
            "{}{},",
            if i % 12 == 0 { "\n    " } else { " " },
            grouped(*n)
        );
    }
    out.push_str("\n];\n\n#[rustfmt::skip]\n");
    let _ = writeln!(out, "pub(super) static MODELS: [u8; {}] = [", bytes.len());
    for (words, line) in lines {
        let _ = write!(out, "    // {words}\n   ");
        for byte in line {
            let _ = write!(out, " {byte},");
        }
        out.push('\n');
    }
    out.push_str("];\n");
    Ok(out)
}

/// `1_048_576`.
fn grouped(n: u32) -> String {
    let digits = n.to_string();
    let mut s = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            s.push('_');
        }
        s.push(c);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 101 servers: ours, and others that have two models each.
    fn download(change: impl Fn(&str, String) -> String) -> String {
        const HALF: &str = r#""modalities":{"input":["text","image"],"output":["text"]},"tool_call":true,"reasoning":true,"reasoning_options":[{"type":"toggle"},{"type":"effort","values":["low","high"]}]"#;
        let model = |id: &str, rest: &str| format!(r#""{id}":{{"id":"{id}",{HALF},{rest}}}"#);
        let priced = |id: &str| {
            let cost = r#""input":2,"output":10,"cache_read":0.125"#;
            let long = r#""input":4,"output":15.50,"cache_read":0.25,"cache_write":5,"tier":{"type":"context","size":272000}"#;
            let rest = format!(
                r#""limit":{{"context":1050000,"input":922000,"output":128000}},"cost":{{{cost},"tiers":[{{{long}}}]}}"#
            );
            model(id, &rest)
        };
        let mut all = Vec::new();
        for (name, _) in SERVERS {
            let mut models = [priced("First-1.5"), priced("first-2")].to_vec();
            if name == "anthropic" {
                models.extend(MISSING.map(|m| priced(m.2)));
                models.push(priced("claude-opus-4-5-20251101"));
            }
            if name == "deepseek" || name == "minimax" {
                models.push(priced("deepseek-1"));
            }
            all.push((name.to_owned(), models));
        }
        for i in 0..94 {
            // A few servers grant less, one nonsense.
            let window = [200_000, 1_000_000, 1_000_000, 1_000_000, 3][(i % 50).min(4)];
            let limit = format!(r#""limit":{{"context":{window},"output":64000}}"#);
            let mut models = [
                model("vendor/Some.Model", &limit),
                model("some-model-2026-01-05", &limit),
            ]
            .to_vec();
            // (Enough of them for a table.)
            models.extend((0..100).map(|n| model(&format!("m{n}"), &limit)));
            all.push((format!("s{i}"), models));
        }
        let servers = all.into_iter().map(|(name, models)| {
            let models = models.join(",");
            change(
                &name,
                format!(r#""{name}":{{"id":"{name}","models":{{{models}}}}}"#),
            )
        });
        format!("{{{}}}", servers.collect::<Vec<_>>().join(","))
    }

    #[test]
    #[cfg_attr(miri, ignore = "runs when the table is made; half an hour under Miri")]
    fn what_goes_in_comes_out() {
        let text = download(|_, server| server);
        let entries = entries(&text).unwrap();
        let (lines, numbers) = encode(&entries).unwrap();
        let bytes: Vec<u8> = lines.iter().flat_map(|l| &l.1).copied().collect();
        let table = Table {
            models: &bytes,
            numbers: &numbers,
        };
        for ((id, at), facts) in &entries {
            let base = at.checked_sub(1).map_or("", |at| SERVERS[at].1);
            assert_eq!(table.facts(base, id), *facts, "{base} {id}");
        }
        let rates = |input, cached, written, output| Rates {
            input,
            cached,
            written,
            output,
        };
        let first = Facts {
            window: Some(1_050_000),
            input: Some(922_000),
            max_output: Some(128_000),
            efforts: Some(Efforts(0b1_0100)),
            images: Some(true),
            price: Some(Price {
                rates: rates(2_000, 125, 2_000, 10_000),
                long: Some(Long {
                    over: 272_000,
                    rates: rates(4_000, 250, 5_000, 15_500),
                }),
            }),
        };
        for (_, base) in SERVERS {
            assert_eq!(table.facts(base, "First-1.5"), first);
        }
        // Seven servers are not enough for the others.
        assert_eq!(table.facts("", "first-1-5"), Facts::default());
        assert_eq!(table.facts(SERVERS[0].1, "claude-mythos-5-1"), first);
        let known = |id| table.facts(SERVERS[0].1, id).efforts;
        assert_eq!(known("claude-opus-4-5-20251101"), Some(Efforts(0)));
        assert_eq!(table.facts(SERVERS[3].1, "deepseek-1").price, None);
        // What most grant, under any of its names.
        for id in ["some-model", "Some.Model", "x/y/some-model-20260105"] {
            let some = table.facts("https://openrouter.ai/api/v1", id);
            assert_eq!((some.window, some.input), (Some(1_000_000), None));
            assert_eq!((some.max_output, some.price), (Some(64_000), None));
        }
        // The dated one is the same, so it is left out.
        assert!(!entries.keys().any(|(id, _)| id.contains("2026")));
        let words = compile(&text).unwrap();
        let line = "// openai/first-2: window 1050000 input 922000 output 128000 efforts [\"low\", \"high\"] images costs 2000/125/2000/10000, over 272000 costs 4000/250/5000/15500\n";
        assert!(words.contains(line), "{words}");
        assert_eq!(compile(&text), Ok(words), "the same again");
    }

    #[test]
    #[cfg_attr(miri, ignore = "runs when the table is made; half an hour under Miri")]
    fn nonsense_is_refused() {
        for (from, to, why) in [
            (r#""input":2,"#, r#""input":-2,"#, "no price"),
            (r#""input":2,"#, r#""input":2e9,"#, "no price"),
            (r#""input":2,"#, r#""input":2000,"#, "no price"),
            (r#""input":2,"#, r#""input":0,"#, "make no sense"),
            (
                r#""input":2,"#,
                r#""input":0.0001,"#,
                "no price in thousandths",
            ),
            (
                r#""cache_read":0.125"#,
                r#""cache_read":3"#,
                "make no sense",
            ),
            (r#""output":15.50"#, r#""output":9"#, "long prompts"),
            (r#""type":"context""#, r#""type":"hour""#, "long prompts"),
            (r#""context":1050000"#, r#""context":0"#, "limits"),
            (r#""input":922000"#, r#""input":9220000"#, "limits"),
            (r#""output":128000"#, r#""output":9999999"#, "limits"),
            (
                r#""values":["low""#,
                r#""values":["ultra""#,
                "unknown effort",
            ),
            (r#""id":"First-1.5""#, r#""id":"a\nb""#, "not an id"),
            (r#""id":"First-1.5""#, r#""id":"first-2""#, "twice"),
            (r#""first-2":"#, r#""First-1.5":"#, "the same key twice"),
            (
                "claude-fable-5-2",
                "claude-mythos-5-2",
                "claude-mythos-5-2 is like",
            ),
            (
                "claude-opus-4-5-20251101",
                "claude-opus-9",
                "no effort of claude-opus-4-5",
            ),
        ] {
            let text = download(|name, server| {
                if name == "anthropic" {
                    assert!(server.contains(from), "{from}");
                    server.replace(from, to)
                } else {
                    server
                }
            });
            let error = compile(&text).unwrap_err();
            assert!(error.contains(why), "{from} {to}: {error}");
        }
        assert!(compile("<html>").is_err() && compile("{}").is_err());
        let gone = download(|_, server| server.replace("m1", "n1"));
        assert!(compile(&gone.replacen("openai", "other", 2)).is_ok());
        let few = download(|_, server| server.replace(r#""tool_call":true"#, r#""x":1"#));
        assert!(compile(&few).is_err());
    }

    /// Any text at all is a table or an error.
    #[test]
    fn any_text() {
        bolero::check!().with_type::<String>().for_each(|text| {
            let _ = compile(text);
            let _ = thousandths(text);
        });
    }
}
