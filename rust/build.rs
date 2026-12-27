//! Puts `harness.manifest` into the program on Windows, whatever the profile.
#![expect(clippy::disallowed_methods, reason = "how Cargo talks to it")]

fn main() {
    println!("cargo:rerun-if-changed=harness.manifest");
    let target = |what: &str| std::env::var(format!("CARGO_CFG_TARGET_{what}"));
    if target("OS").as_deref() != Ok("windows") || target("ENV").as_deref() != Ok("msvc") {
        return;
    }
    let file = concat!(env!("CARGO_MANIFEST_DIR"), "/harness.manifest");
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{file}");
}
