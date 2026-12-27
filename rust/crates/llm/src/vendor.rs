//! The vendors users have a key for: all there is to say of one is its row
//! here.

use crate::{Anthropic, OpenAi, Protocol};

/// Whom a key is for. (There are no variables without a name.)
#[derive(Clone, Copy, Debug)]
pub struct Vendor {
    /// What users call it.
    pub name: &'static str,
    /// The variable that holds the key.
    pub key: &'static str,
    /// The one that holds a bearer token instead. (`OpenAi`'s keys are sent
    /// as such anyway.)
    pub token: &'static str,
    /// The one that holds another base URL.
    pub base_var: &'static str,
    /// How it speaks.
    pub protocol: &'static dyn Protocol,
    /// Where it is.
    pub base: &'static str,
    /// What to start with; empty: the user has to say.
    pub model: &'static str,
    /// Its number in the table of models, which has facts and prices of its
    /// own for it; 0: those most servers give.
    pub(crate) nth: u8,
}

const fn vendor(
    (name, nth): (&'static str, u8),
    key: &'static str,
    protocol: &'static dyn Protocol,
    base: &'static str,
) -> Vendor {
    Vendor {
        name,
        key,
        token: "",
        base_var: "",
        protocol,
        base,
        model: "",
        nth,
    }
}

/// Its number: models.dev has another name for it.
pub(crate) const MOONSHOT: u8 = 6;

/// The first one with a key answers first.
pub const VENDORS: &[Vendor] = &[
    Vendor {
        token: "ANTHROPIC_AUTH_TOKEN",
        base_var: "ANTHROPIC_BASE_URL",
        model: "claude-opus-5-6",
        ..vendor(
            ("anthropic", 1),
            "ANTHROPIC_API_KEY",
            &Anthropic,
            Anthropic::BASE,
        )
    },
    Vendor {
        base_var: "OPENAI_BASE_URL",
        ..vendor(("openai", 2), "OPENAI_API_KEY", &OpenAi, OpenAi::BASE)
    },
    Vendor {
        model: "deepseek-v4-pro",
        ..vendor(
            ("deepseek", 4),
            "DEEPSEEK_API_KEY",
            &Anthropic,
            "https://api.deepseek.com/anthropic",
        )
    },
    vendor(
        ("minimax", 5),
        "MINIMAX_API_KEY",
        &Anthropic,
        "https://api.minimax.io/anthropic",
    ),
    vendor(
        ("moonshot", MOONSHOT),
        "MOONSHOT_API_KEY",
        &OpenAi,
        "https://api.moonshot.ai/v1",
    ),
    vendor(
        ("openrouter", 0),
        "OPENROUTER_API_KEY",
        &OpenAi,
        "https://openrouter.ai/api/v1",
    ),
    Vendor {
        model: "grok-4.7",
        ..vendor(
            ("xai", 3),
            "XAI_API_KEY",
            &OpenAi,
            "https://api.grok.com/v1",
        )
    },
    Vendor {
        token: "ZAI_API_KEY",
        ..vendor(("zai", 7), "", &Anthropic, "https://api.z.ai/api/anthropic")
    },
];

/// The number of the server at the URL `base`; 0: any other.
pub(crate) fn server(base: &str) -> u8 {
    fn host(url: &str) -> Option<&str> {
        url.strip_prefix("https://")?.split('/').next()
    }
    let Some(asked) = host(base) else { return 0 };
    let is = |v: &&Vendor| host(v.base).is_some_and(|h| h.eq_ignore_ascii_case(asked));
    VENDORS.iter().find(is).map_or(0, |v| v.nth)
}
