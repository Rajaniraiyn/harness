//! What the command line and the environment ask for (pure: `main` reads
//! them).

use std::ffi::OsString;
use std::sync::Arc;

use llm::{Anthropic, OpenAi, Protocol, Provider};

pub(crate) const VERSION: &str = concat!("harness ", env!("CARGO_PKG_VERSION"), "\n");

pub(crate) const HELP: &str = concat!(
    "harness ",
    env!("CARGO_PKG_VERSION"),
    "\nA small coding agent for the terminal.

Usage: harness [PROMPT]...

With a prompt: starts with it (and, when not on a terminal, answers only it).

Environment:
  ANTHROPIC_API_KEY     Claude models; or ANTHROPIC_AUTH_TOKEN, a bearer token
  OPENAI_API_KEY        OpenAI models, through the Responses API
  ANTHROPIC_BASE_URL    Another server speaking the same protocol; it may
  OPENAI_BASE_URL       need no key
  DEEPSEEK_API_KEY, MINIMAX_API_KEY, MOONSHOT_API_KEY, OPENROUTER_API_KEY,
  XAI_API_KEY, ZAI_API_KEY
                        The models of these; any number of keys can be set
  HARNESS_MODEL         The model to start with: `id` or `provider/id`
                        (/model lists them)

  HARNESS_COMPACT       An idle conversation of so many tokens is summed up just
                        before the provider's cache forgets it (else 100000;
                        0: never). /compact does it at any time

Options:
  -h, --help     Print this help
  -V, --version  Print the version
"
);

/// What the arguments ask for.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Args {
    /// A session, starting with this message.
    Run(Option<String>),
    /// Print this page.
    Print(&'static str),
    /// Be the hub. (Not for people: this is how the program starts itself.)
    Hub,
}

/// The argument that says so.
pub(crate) const HUB: &str = "--hub";

/// Read the arguments (without the program's name): the words of a prompt.
/// After `--` everything is.
pub(crate) fn args(args: impl IntoIterator<Item = OsString>) -> Result<Args, String> {
    let mut words: Vec<String> = Vec::new();
    let mut options = true;
    for arg in args {
        let word = arg
            .into_string()
            .map_err(|a| format!("not UTF-8: {}", a.display()))?;
        match word.as_str() {
            "--" if options => options = false,
            "-h" | "--help" if options => return Ok(Args::Print(HELP)),
            "-V" | "--version" if options => return Ok(Args::Print(VERSION)),
            HUB if options && words.is_empty() => return Ok(Args::Hub),
            w if options && w.len() > 1 && w.starts_with('-') => {
                return Err(format!("unknown option {w} (see --help)"));
            }
            _ => words.push(word),
        }
    }
    Ok(Args::Run((!words.is_empty()).then(|| words.join(" "))))
}

/// See `HARNESS_COMPACT`.
const COMPACT: u64 = 100_000;

/// Whom a key is for.
struct Vendor {
    name: &'static str,
    /// The variables that hold the key, and another base URL (or none).
    key: &'static str,
    base_var: &'static str,
    protocol: &'static dyn Protocol,
    base: &'static str,
    /// The key is a bearer token (`OpenAi`'s always are).
    bearer: bool,
    /// What to start with; empty: what the protocol says, or the user.
    model: &'static str,
}

const fn vendor(
    name: &'static str,
    key: &'static str,
    protocol: &'static dyn Protocol,
    base: &'static str,
) -> Vendor {
    Vendor {
        name,
        key,
        base_var: "",
        protocol,
        base,
        bearer: false,
        model: "",
    }
}

/// The first one with a key answers first.
const VENDORS: &[Vendor] = &[
    Vendor {
        base_var: "ANTHROPIC_BASE_URL",
        ..vendor(
            "anthropic",
            "ANTHROPIC_API_KEY",
            &Anthropic,
            Anthropic::BASE,
        )
    },
    Vendor {
        base_var: "OPENAI_BASE_URL",
        ..vendor("openai", "OPENAI_API_KEY", &OpenAi, OpenAi::BASE)
    },
    Vendor {
        model: "deepseek-v4-pro",
        ..vendor(
            "deepseek",
            "DEEPSEEK_API_KEY",
            &Anthropic,
            "https://api.deepseek.com/anthropic",
        )
    },
    vendor(
        "minimax",
        "MINIMAX_API_KEY",
        &Anthropic,
        "https://api.minimax.io/anthropic",
    ),
    vendor(
        "moonshot",
        "MOONSHOT_API_KEY",
        &OpenAi,
        "https://api.moonshot.ai/v1",
    ),
    vendor(
        "openrouter",
        "OPENROUTER_API_KEY",
        &OpenAi,
        "https://openrouter.ai/api/v1",
    ),
    Vendor {
        model: "grok-4.7",
        ..vendor("xai", "XAI_API_KEY", &OpenAi, "https://api.grok.com/v1")
    },
    Vendor {
        bearer: true,
        ..vendor(
            "zai",
            "ZAI_API_KEY",
            &Anthropic,
            "https://api.z.ai/api/anthropic",
        )
    },
];

/// Who answers, as the environment asks for; `var` looks a variable up.
pub(crate) fn config(
    var: &dyn Fn(&str) -> Option<String>,
    system: String,
) -> Result<hub::Config, &'static str> {
    let var = |name: &str| {
        let value = var(name)?;
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_owned())
    };
    let mut providers = Vec::new();
    let mut model = var("HARNESS_MODEL");
    for vendor in VENDORS {
        let base = (!vendor.base_var.is_empty()).then(|| var(vendor.base_var));
        let base = base.flatten();
        let key = var(vendor.key);
        let token = (key.is_none() && vendor.name == "anthropic")
            .then(|| var("ANTHROPIC_AUTH_TOKEN"))
            .flatten();
        if base.is_none() && key.is_none() && token.is_none() {
            continue;
        }
        let bearer = vendor.bearer || token.is_some();
        let key = key.or(token).unwrap_or_default();
        let base = base.as_deref().unwrap_or(vendor.base);
        let mut to = Provider::new(vendor.protocol, base, &key);
        vendor.name.clone_into(&mut to.name);
        to.bearer = bearer;
        if providers.is_empty() && !vendor.model.is_empty() {
            model.get_or_insert_with(|| format!("{}/{}", vendor.name, vendor.model));
        }
        providers.push(Arc::new(to));
    }
    if providers.is_empty() {
        return Err(
            "no model to talk to: set ANTHROPIC_API_KEY, OPENAI_API_KEY or another (see --help)",
        );
    }
    let compact = match var("HARNESS_COMPACT") {
        None => COMPACT,
        Some(tokens) => tokens
            .parse()
            .map_err(|_| "HARNESS_COMPACT is not a number of tokens")?,
    };
    Ok(hub::Config {
        compact,
        providers,
        model,
        system,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(argv: &[&str]) -> Result<Args, String> {
        args(argv.iter().map(OsString::from))
    }

    #[test]
    fn words_are_the_prompt() {
        let prompt = |p: &str| Ok(Args::Run(Some(p.to_owned())));
        assert_eq!(run(&[]), Ok(Args::Run(None)));
        assert_eq!(run(&["fix", "the tests"]), prompt("fix the tests"));
        assert_eq!(run(&["--", "--help", "--"]), prompt("--help --"));
        assert_eq!(run(&["a", "-"]), prompt("a -"));
        assert_eq!(run(&["a", "-h"]), Ok(Args::Print(HELP)));
        assert_eq!(run(&["--version"]), Ok(Args::Print(VERSION)));
        assert!(run(&["--model", "x"]).is_err());
    }

    fn with(vars: &[(&str, &str)]) -> Result<hub::Config, &'static str> {
        let var = |name: &str| {
            let found = vars.iter().find(|(n, _)| *n == name);
            found.map(|(_, v)| (*v).to_owned())
        };
        config(&var, String::new())
    }

    #[test]
    fn every_vendor_has_a_key_and_a_place() {
        let all: Vec<_> = VENDORS.iter().map(|v| (v.key, "k")).collect();
        let all = with(&all).unwrap();
        assert_eq!((all.providers.len(), all.model), (VENDORS.len(), None));
        for v in VENDORS {
            let alone = with(&[(v.key, "k")]).unwrap();
            assert_eq!(alone.providers[0].name, v.name);
            assert!(HELP.contains(v.key), "{}", v.key);
            let model = (!v.model.is_empty()).then(|| format!("{}/{}", v.name, v.model));
            assert_eq!(alone.model, model);
        }
        assert_eq!(all.compact, COMPACT);
        let never = with(&[("XAI_API_KEY", "k"), ("HARNESS_COMPACT", "0")]);
        assert_eq!(never.unwrap().compact, 0);
        assert!(with(&[("XAI_API_KEY", "k"), ("HARNESS_COMPACT", "x")]).is_err());
        let chosen = with(&[("XAI_API_KEY", "k"), ("HARNESS_MODEL", "m")]).unwrap();
        assert_eq!(chosen.model.as_deref(), Some("m"));
    }

    #[test]
    fn keys_choose_the_providers() {
        assert!(with(&[]).is_err());
        assert!(
            with(&[("ANTHROPIC_API_KEY", " ")]).is_err(),
            "blank is unset"
        );
        let both = with(&[
            ("OPENAI_API_KEY", "o"),
            ("ANTHROPIC_API_KEY", " a\n"),
            ("ANTHROPIC_AUTH_TOKEN", "t"),
            ("HARNESS_MODEL", "openai/x"),
        ])
        .unwrap();
        let shown = |c: &hub::Config| -> Vec<(String, String, String, bool)> {
            let of = |p: &Arc<Provider>| (p.name.clone(), p.base.clone(), p.key.clone(), p.bearer);
            c.providers.iter().map(of).collect()
        };
        let claude = "https://api.anthropic.com";
        assert_eq!(
            shown(&both),
            [
                ("anthropic".into(), claude.into(), "a".into(), false),
                (
                    "openai".into(),
                    "https://api.openai.com/v1".into(),
                    "o".into(),
                    false
                ),
            ]
        );
        assert_eq!(both.model.as_deref(), Some("openai/x"));
        let token = with(&[("ANTHROPIC_AUTH_TOKEN", "t")]).unwrap();
        assert_eq!(
            shown(&token),
            [("anthropic".into(), claude.into(), "t".into(), true)]
        );
        let local = with(&[("OPENAI_BASE_URL", "http://localhost:1/v1/")]).unwrap();
        assert_eq!(
            shown(&local),
            [(
                "openai".into(),
                "http://localhost:1/v1".into(),
                String::new(),
                false
            )]
        );
    }
}
