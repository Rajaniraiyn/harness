//! What tokens cost: the vendors' list prices, for their own servers.
//!
//! From platform.claude.com/docs/en/about-claude/pricing and
//! developers.openai.com/api/docs/pricing, 2026-12-23. No API tells them, so
//! a model that is not here has no price, rather than a guessed one.

use crate::message::Usage;
use crate::provider::Protocol;

/// Billionths of a dollar for a token (thousandths of one for a million).
#[derive(Clone, Copy, Debug)]
pub struct Price {
    /// The model's id, without a date.
    pub model: &'static str,
    /// An input token; written to the cache it is a quarter more.
    pub input: u32,
    /// One read from the cache.
    pub cached: u32,
    /// An output token.
    pub output: u32,
    /// What long prompts cost more.
    pub long: Option<&'static Long>,
}

/// All tokens of a request with a prompt over a limit cost more.
#[derive(Clone, Copy, Debug)]
pub struct Long {
    /// Input tokens, cached ones included.
    pub over: u64,
    /// Times the input prices, in halves.
    pub input: u64,
    /// Times the output price, in halves.
    pub output: u64,
}

const fn price(model: &'static str, input: u32, cached: u32, output: u32) -> Price {
    Price {
        model,
        input,
        cached,
        output,
        long: None,
    }
}

const fn long(price: Price, long: &'static Long) -> Price {
    Price {
        long: Some(long),
        ..price
    }
}

const fn gpt(model: &'static str, input: u32, cached: u32, output: u32) -> Price {
    const LONG: &Long = &Long {
        over: 272_000,
        input: 4,
        output: 3,
    };
    long(price(model, input, cached, output), LONG)
}

const HAIKU: &Long = &Long {
    over: 100_000,
    input: 10,
    output: 10,
};

pub(crate) const CLAUDE: &[Price] = &[
    price("claude-fable-5-2", 8_000, 200, 40_000),
    price("claude-mythos-5-2", 8_000, 200, 40_000),
    price("claude-fable-5-1", 10_000, 250, 50_000),
    price("claude-mythos-5-1", 10_000, 250, 50_000),
    price("claude-fable-5", 10_000, 1_000, 50_000),
    price("claude-mythos-5", 10_000, 1_000, 50_000),
    price("claude-opus-5-6", 4_000, 200, 20_000),
    price("claude-opus-5-5", 4_000, 200, 20_000),
    price("claude-opus-5", 5_000, 500, 25_000),
    price("claude-opus-4-8", 5_000, 500, 25_000),
    price("claude-opus-4-7", 5_000, 500, 25_000),
    price("claude-opus-4-6", 5_000, 500, 25_000),
    price("claude-opus-4-5", 5_000, 500, 25_000),
    price("claude-sonnet-5-6", 2_000, 100, 10_000),
    price("claude-sonnet-5-5", 2_000, 100, 10_000),
    price("claude-sonnet-5", 2_000, 200, 10_000),
    price("claude-sonnet-4-6", 3_000, 300, 15_000),
    long(price("claude-haiku-5-5", 100, 10, 500), HAIKU),
    price("claude-haiku-4-5", 1_000, 100, 5_000),
];

pub(crate) const GPT: &[Price] = &[
    gpt("gpt-6.3-astra", 8_000, 400, 40_000),
    gpt("gpt-6.2-astra", 8_000, 400, 40_000),
    gpt("gpt-6-astra", 10_000, 1_000, 50_000),
    gpt("gpt-6.2-sol", 2_000, 100, 10_000),
    gpt("gpt-6.1-sol", 2_000, 100, 10_000),
    gpt("gpt-6-sol", 2_000, 200, 10_000),
    gpt("gpt-6.1-terra", 1_000, 50, 5_000),
    gpt("gpt-6-luna", 100, 10, 500),
    gpt("gpt-5.6-sol", 5_000, 500, 30_000),
    gpt("gpt-5.6-terra", 2_000, 200, 12_000),
    gpt("gpt-5.6-luna", 200, 20, 1_200),
    gpt("gpt-5.5", 5_000, 500, 30_000),
    gpt("gpt-5.5-pro", 30_000, 30_000, 180_000),
    gpt("gpt-5.4", 2_500, 250, 15_000),
    gpt("gpt-5.4-pro", 30_000, 30_000, 180_000),
    price("gpt-5.4-mini", 750, 75, 4_500),
    price("gpt-5.4-nano", 200, 20, 1_250),
    price("gpt-5.2", 1_750, 175, 14_000),
    price("gpt-5.2-pro", 21_000, 21_000, 168_000),
    price("gpt-5.1", 1_250, 125, 10_000),
];

/// What a request to `model` at the server at `base` costs, in billionths of
/// a dollar. (Others than the protocol's own have prices of their own.)
pub(crate) fn cost(protocol: &dyn Protocol, base: &str, model: &str, u: Usage) -> Option<u64> {
    let known = base == protocol.home();
    let price = known.then(|| find(protocol.prices(), model)).flatten();
    price.map(|p| p.of(u))
}

/// The price of `model`, whose id may end in a date.
pub(crate) fn find(prices: &'static [Price], model: &str) -> Option<&'static Price> {
    prices.iter().find(|p| {
        let rest = model.strip_prefix(p.model);
        rest.is_some_and(|date| date.is_empty() || date.starts_with("-20"))
    })
}

impl Price {
    /// What a request that used `u` costs, in billionths of a dollar.
    pub(crate) fn of(&self, u: Usage) -> u64 {
        let fresh = u.input.saturating_sub(u.cached).saturating_sub(u.written);
        let sum = |parts: &[(u64, u32)]| {
            parts.iter().fold(0_u64, |sum, &(tokens, each)| {
                sum.saturating_add(tokens.saturating_mul(u64::from(each)))
            })
        };
        let input = sum(&[
            (fresh, self.input),
            (u.cached, self.cached),
            (u.written, self.input + self.input / 4),
        ]);
        let output = sum(&[(u.output, self.output)]);
        match self.long {
            Some(long) if u.input > long.over => {
                input
                    .saturating_mul(long.input)
                    .saturating_add(output.saturating_mul(long.output))
                    / 2
            }
            _ => input.saturating_add(output),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{CLAUDE, GPT, Usage, find};

    fn cost(model: &str, input: u64, cached: u64, written: u64, output: u64) -> Option<u64> {
        let prices = if model.starts_with("gpt") {
            GPT
        } else {
            CLAUDE
        };
        let usage = Usage {
            input,
            cached,
            written,
            output,
            ..Usage::default()
        };
        find(prices, model).map(|p| p.of(usage))
    }

    #[test]
    fn costs_are_the_price_lists() {
        // The pricing page's own example, 0.04 + 0.008 + 0.30 dollars.
        let opus = cost("claude-opus-5-6", 50_000, 40_000, 0, 15_000);
        assert_eq!(opus, Some(348_000_000));
        // Writing to the cache is a quarter more.
        assert_eq!(cost("claude-opus-5-6", 1_000, 0, 1_000, 0), Some(5_000_000));
        // Long prompts, up to the limit and over it.
        assert_eq!(cost("claude-haiku-5-5", 100_000, 0, 0, 0), Some(10_000_000));
        assert_eq!(
            cost("claude-haiku-5-5", 200_000, 0, 0, 10),
            Some(100_025_000)
        );
        assert_eq!(cost("gpt-6-sol", 272_000, 0, 0, 0), Some(544_000_000));
        assert_eq!(cost("gpt-6-sol", 300_000, 0, 0, 100), Some(1_201_500_000));
        // Nonsense counts do not overflow.
        assert!(cost("gpt-6-sol", 1, u64::MAX, u64::MAX, u64::MAX).is_some());
    }

    #[test]
    fn only_the_vendors_server_has_its_prices() {
        let events = [
            r#"{"type":"message_start","message":{"id":"m","model":"claude-opus-5-6","usage":{"input_tokens":10,"cache_read_input_tokens":100,"cache_creation_input_tokens":20,"output_tokens":1}}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}"#,
        ];
        let cost = |base: &str| {
            let mut stream = crate::Stream::new(&crate::Anthropic, base);
            for event in events {
                stream.event(event, &mut |_| {}).unwrap();
            }
            let usage = stream.into_reply().usage;
            assert_eq!((usage.input, usage.written), (130, 20));
            usage.cost
        };
        let want = 10 * 4_000 + 100 * 200 + 20 * 5_000 + 5 * 20_000;
        assert_eq!(cost(crate::Anthropic::BASE), Some(want));
        assert_eq!(cost("http://localhost:1"), None);
    }

    #[test]
    fn a_price_is_that_models_own() {
        assert_eq!(find(CLAUDE, "claude-opus-5-6").unwrap().input, 4_000);
        assert_eq!(find(CLAUDE, "claude-opus-5").unwrap().input, 5_000);
        let dated = find(CLAUDE, "claude-haiku-4-5-20251001").unwrap();
        assert_eq!(dated.model, "claude-haiku-4-5");
        assert_eq!(find(GPT, "gpt-5.4-2026-03-05").unwrap().model, "gpt-5.4");
        for unknown in ["claude-opus-5-7", "claude-opus", "claude-opus-5-6-fast"] {
            assert!(find(CLAUDE, unknown).is_none(), "{unknown}");
        }
        assert!(find(GPT, "gpt-5.4-new").is_none());
    }
}
