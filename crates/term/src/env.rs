//! The process environment handed to the app ([`os::Env`]).

use std::ffi::OsString;
use std::path::PathBuf;

/// Read the environment once, at startup: working directory, `TERM`, and
/// the per-user state directory (`<base>/harness`, not created here;
/// [`RealFs::write_atomic`](crate::RealFs) creates missing parents):
///
/// | OS | base |
/// |----|------|
/// | Linux & other Unix | `$XDG_STATE_HOME` if absolute, else `~/.local/state` |
/// | macOS | `~/Library/Application Support` |
/// | Windows | `%LOCALAPPDATA%` (what the shell says would load it, and half of the desktop) |
pub fn env() -> os::Env {
    os::Env {
        cwd: std::env::current_dir().unwrap_or_default(),
        term: std::env::var("TERM").ok(),
        state_dir: state_base().map(|b| b.join("harness")),
        no_color: std::env::var("NO_COLOR").ok(),
    }
}

#[cfg(all(unix, not(target_vendor = "apple")))]
fn state_base() -> Option<PathBuf> {
    state_base_from(absolute("XDG_STATE_HOME"), absolute("HOME"))
}

#[cfg(target_vendor = "apple")]
fn state_base() -> Option<PathBuf> {
    absolute("HOME").map(|h| h.join("Library").join("Application Support"))
}

#[cfg(windows)]
fn state_base() -> Option<PathBuf> {
    absolute("LOCALAPPDATA")
}

#[cfg_attr(
    all(not(test), any(target_vendor = "apple", windows)),
    expect(
        dead_code,
        reason = "the XDG rule is non-Apple Unix only; tested everywhere"
    )
)]
fn state_base_from(xdg: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
    xdg.or_else(|| home.map(|h| h.join(".local").join("state")))
}

/// The directory in this variable: an empty or relative one is none.
fn absolute(name: &str) -> Option<PathBuf> {
    absolute_path(std::env::var_os(name)?)
}

fn absolute_path(value: OsString) -> Option<PathBuf> {
    Some(PathBuf::from(value)).filter(|p| p.is_absolute())
}

#[cfg(test)]
mod tests {
    use super::{absolute_path, state_base_from};
    use std::path::PathBuf;

    #[test]
    fn xdg_rule() {
        let home = Some(PathBuf::from("/home/u"));
        assert_eq!(
            state_base_from(Some("/x/state".into()), home.clone()),
            Some(PathBuf::from("/x/state"))
        );
        assert_eq!(absolute_path("rel".into()), None);
        assert_eq!(absolute_path("".into()), None);
        assert_eq!(
            state_base_from(None, home),
            Some(PathBuf::from("/home/u/.local/state"))
        );
        assert_eq!(state_base_from(None, None), None);
    }

    #[test]
    fn env_has_cwd() {
        let e = super::env();
        assert!(e.cwd.is_absolute());
        if let Some(s) = e.state_dir {
            assert!(s.ends_with("harness"));
        }
    }
}
