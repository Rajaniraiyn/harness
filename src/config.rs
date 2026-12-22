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
  HARNESS_MODEL         The model to start with: `id` or `provider/id`
                        (/model lists them)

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
    let mut add = |protocol: &'static dyn Protocol,
                   base: Option<String>,
                   home: &str,
                   key: Option<String>,
                   bearer| {
        let mut to = Provider::new(
            protocol,
            base.as_deref().unwrap_or(home),
            &key.unwrap_or_default(),
        );
        to.bearer = bearer;
        providers.push(Arc::new(to));
    };
    let base = var("ANTHROPIC_BASE_URL");
    let key = var("ANTHROPIC_API_KEY");
    let token = var("ANTHROPIC_AUTH_TOKEN").filter(|_| key.is_none());
    if base.is_some() || key.is_some() || token.is_some() {
        let bearer = token.is_some();
        add(&Anthropic, base, Anthropic::BASE, key.or(token), bearer);
    }
    let base = var("OPENAI_BASE_URL");
    let key = var("OPENAI_API_KEY");
    if base.is_some() || key.is_some() {
        add(&OpenAi, base, OpenAi::BASE, key, false);
    }
    if providers.is_empty() {
        return Err("no model to talk to: set ANTHROPIC_API_KEY or OPENAI_API_KEY (see --help)");
    }
    Ok(hub::Config {
        providers,
        model: var("HARNESS_MODEL"),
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
