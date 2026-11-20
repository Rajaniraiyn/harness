//! Echo REPL and CLI subcommands.

mod agent;
mod cli;
mod cmd;

use std::process::ExitCode;

use cli::Cli;

fn main() -> ExitCode {
    match cli::parse() {
        Ok(Cli::Ping(ping)) => rt::run(ping.run()),
        // The REPL drives its own async editor loop (`rt::run`).
        Ok(Cli::Agent(agent)) => agent.run(),
        Err(code) => code,
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    /// Enforce lazy `Foundation.framework` loading: `-Wl,-dead_strip_dylibs`
    /// drops it only while no `net` symbol links directly to Foundation.
    #[test]
    fn foundation_is_not_eagerly_linked() {
        let exe = std::env::current_exe().expect("current_exe");
        let out = std::process::Command::new("otool")
            .arg("-L")
            .arg(&exe)
            .output()
            .expect("otool -L");
        assert!(out.status.success(), "otool -L failed");
        let libs = String::from_utf8_lossy(&out.stdout);
        assert!(
            !libs.contains("Foundation.framework"),
            "Foundation.framework became eagerly linked:\n{libs}"
        );
    }
}
