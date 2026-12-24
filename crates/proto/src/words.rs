//! Numbers in words, the same in every front end (pure).

use crate::Usage;

/// `1.5k in (1.2k cached) \u{b7} 300 out \u{b7} $0.012`.
pub fn tokens(u: Usage) -> String {
    let cached = match u.cached {
        0 => String::new(),
        n => format!(" ({} cached)", count(n)),
    };
    let (input, output) = (count(u.input), count(u.output));
    format!(
        "{input} in{cached} \u{b7} {output} out{}",
        dollars(u.cost, u.more)
    )
}

/// All of a conversation's.
pub fn usage(context: u64, all: Usage) -> String {
    format!("{} \u{b7} context {}", tokens(all), count(context))
}

/// How full the conversation is; nothing while it is short.
pub fn context(used: u64, window: u64) -> String {
    match (used, used.saturating_mul(100).checked_div(window)) {
        (0..1_000, _) => String::new(),
        (_, None) => format!("{} context", count(used)),
        (_, Some(share)) => format!("{} context ({share}%)", count(used)),
    }
}

/// Where the conversation went back to.
pub fn rewound(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default();
    format!("back to before: {line}")
}

/// What became of the conversation.
pub fn compacted(from: u64, to: u64) -> String {
    format!(
        "compacted: {} tokens \u{2192} about {}",
        count(from),
        count(to)
    )
}

/// What reading the conversation again takes.
pub fn again(cached: u64, cost: Option<u64>) -> String {
    let cost = dollars(cost.unwrap_or(0), false);
    format!("reads {} tokens again{cost}", count(cached))
}

/// ` \u{b7} $0.012`; with a `+` if that is not all, nothing if unknown.
fn dollars(cost: u64, more: bool) -> String {
    let more = if more { "+" } else { "" };
    // Two digits that count, at least cents.
    let digits: u32 = match cost {
        0 => return String::new(),
        1_000_000_000.. => 2,
        10_000_000.. => 3,
        _ => 4,
    };
    let unit = 10_u64.pow(9 - digits);
    let n = cost.saturating_add(unit / 2) / unit;
    if n == 0 {
        return " \u{b7} <$0.0001".to_owned();
    }
    let one = 10_u64.pow(digits);
    let width = digits as usize;
    format!(" \u{b7} ${}.{:0width$}{more}", n / one, n % one)
}

fn count(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{}.{}k", n / 1_000, n % 1_000 / 100),
        _ => format!("{}.{}M", n / 1_000_000, n % 1_000_000 / 100_000),
    }
}

#[cfg(test)]
mod tests {
    use super::{Usage, context, tokens};

    #[test]
    fn context_is_a_share_where_that_is_known() {
        assert_eq!(context(420, 200_000), "");
        assert_eq!(context(42_000, 200_000), "42.0k context (21%)");
        assert_eq!(context(42_000, 0), "42.0k context");
    }

    #[test]
    fn dollars_follow_the_tokens() {
        let shown = |cost, more| {
            let usage = Usage {
                input: 1_500,
                cached: 1_200,
                output: 300,
                cost,
                more,
            };
            let all = tokens(usage);
            let rest = all.strip_prefix("1.5k in (1.2k cached) \u{b7} 300 out");
            rest.unwrap().to_owned()
        };
        assert_eq!(shown(0, true), "", "no price is known");
        assert_eq!(shown(20_000, false), " \u{b7} <$0.0001");
        assert_eq!(shown(4_240_000, false), " \u{b7} $0.0042");
        assert_eq!(shown(12_400_000, false), " \u{b7} $0.012");
        assert_eq!(shown(999_900_000, false), " \u{b7} $1.000");
        assert_eq!(shown(12_345_000_000, true), " \u{b7} $12.35+");
    }
}
