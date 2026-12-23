//! What a request costs, by the server's list prices ([`catalog`]).

use crate::catalog::{self, Price, Rates};
use crate::message::Usage;

/// What a request to `model` at the server at `base` costs, in billionths of
/// a dollar.
pub(crate) fn cost(base: &str, model: &str, used: Usage) -> Option<u64> {
    catalog::facts(base, model).price.map(|p| p.of(used))
}

impl Price {
    /// What a request that used `u` costs, in billionths of a dollar.
    pub(crate) fn of(&self, u: Usage) -> u64 {
        let Rates {
            input,
            cached,
            written,
            output,
        } = match self.long {
            Some(long) if u.input > long.over => long.rates,
            _ => self.rates,
        };
        let fresh = u.input.saturating_sub(u.cached).saturating_sub(u.written);
        [
            (fresh, input),
            (u.cached, cached),
            (u.written, written),
            (u.output, output),
        ]
        .iter()
        .fold(0, |sum: u64, &(tokens, each)| {
            sum.saturating_add(tokens.saturating_mul(each))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{Price, Usage};
    use crate::catalog::facts;

    const CLAUDE: &str = crate::Anthropic::BASE;
    const GPT: &str = crate::OpenAi::BASE;

    fn find(base: &str, model: &str) -> Option<Price> {
        facts(base, model).price
    }

    fn cost(model: &str, input: u64, cached: u64, written: u64, output: u64) -> Option<u64> {
        let base = if model.starts_with("gpt") {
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
        find(base, model).map(|p| p.of(usage))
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
        assert_eq!(find(CLAUDE, "claude-opus-5-6").unwrap().rates.input, 4_000);
        assert_eq!(find(CLAUDE, "claude-opus-5").unwrap().rates.input, 5_000);
        let dated = find(CLAUDE, "claude-haiku-4-5-20251001").unwrap();
        assert_eq!(Some(dated), find(CLAUDE, "claude-haiku-4-5"));
        let dated = find(GPT, "gpt-5.4-2026-03-05").unwrap();
        assert_eq!(Some(dated), find(GPT, "gpt-5.4"));
        for unknown in ["claude-opus-5-7", "claude-opus", "claude-opus-5-6-fast"] {
            assert!(find(CLAUDE, unknown).is_none(), "{unknown}");
        }
        assert!(find(GPT, "gpt-5.4-new").is_none());
    }
}
