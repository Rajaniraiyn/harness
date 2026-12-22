//! What the command line and the environment ask for (pure: `main` reads
//! them).

use std::ffi::OsString;
use std::sync::Arc;

use llm::Provider;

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
  HARNESS_MODEL         The model to start with: `id` or `provider/id`
                        (/model lists them)
  HARNESS_EFFORT        How hard it thinks, such as low, medium or high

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
}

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
            w if options && w.len() > 1 && w.starts_with('-') => {
                return Err(format!("unknown option {w} (see --help)"));
            }
            _ => words.push(word),
        }
    }
    Ok(Args::Run((!words.is_empty()).then(|| words.join(" "))))
}

/// The session the environment asks for; `var` looks a variable up.
pub(crate) fn config(
    var: impl Fn(&str) -> Option<String>,
    system: String,
    prompt: Option<String>,
) -> Result<app::Config, &'static str> {
    let var = |name: &str| {
        let value = var(name)?;
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_owned())
    };
    let mut providers = Vec::new();
    let mut add = |mut provider: Provider, base: Option<String>| {
        if let Some(base) = base {
            provider = Provider {
                name: provider.name,
                bearer: provider.bearer,
                ..Provider::new(provider.protocol, &base, &provider.key)
            };
        }
        providers.push(Arc::new(provider));
    };
    let base = var("ANTHROPIC_BASE_URL");
    let token = var("ANTHROPIC_AUTH_TOKEN");
    if let Some(key) = var("ANTHROPIC_API_KEY") {
        add(Provider::anthropic(&key), base);
    } else if base.is_some() || token.is_some() {
        let bearer = token.is_some();
        let provider = Provider::anthropic(&token.unwrap_or_default());
        add(Provider { bearer, ..provider }, base);
    }
    let base = var("OPENAI_BASE_URL");
    let key = var("OPENAI_API_KEY");
    if base.is_some() || key.is_some() {
        add(Provider::openai(&key.unwrap_or_default()), base);
    }
    if providers.is_empty() {
        return Err("no model to talk to: set ANTHROPIC_API_KEY or OPENAI_API_KEY (see --help)");
    }
    Ok(app::Config {
        providers,
        model: var("HARNESS_MODEL"),
        effort: var("HARNESS_EFFORT"),
        system,
        first_message: prompt,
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

    fn with(vars: &[(&str, &str)]) -> Result<app::Config, &'static str> {
        let var = |name: &str| {
            let found = vars.iter().find(|(n, _)| *n == name);
            found.map(|(_, v)| (*v).to_owned())
        };
        config(var, String::new(), None)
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
        let shown = |c: &app::Config| -> Vec<(String, String, String, bool)> {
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
