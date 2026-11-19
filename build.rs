//! Windows/MSVC: embed the app manifest and harden the binary. No-op elsewhere.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if os != "windows" || env != "msvc" {
        return;
    }
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("harness.manifest");
    println!("cargo:rerun-if-changed={}", manifest.display());
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!(
        "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
        manifest.display()
    );
    for arg in [
        // trustInfo lives in the manifest file.
        "/MANIFESTUAC:NO",
        // CET shadow stacks (hardware-enforced return addresses; no measurable cost).
        "/CETCOMPAT",
        // Delay/implicit DLL loads only from System32 (no DLL planting from cwd/PATH).
        "/DEPENDENTLOADFLAG:0x800",
    ] {
        println!("cargo:rustc-link-arg-bins={arg}");
    }
}
