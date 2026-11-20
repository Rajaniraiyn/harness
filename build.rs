//! Windows/MSVC: embed the app manifest and harden the binary. No-op elsewhere.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if os == "macos" {
        // Drop unused system dylibs (e.g. libiconv.2.dylib pulled by std).
        println!("cargo:rustc-link-arg-bins=-Wl,-dead_strip_dylibs");
        // Chained fixups (macOS 12+): removes __stub_helper + __la_symbol_ptr
        // and speeds up dyld binding.
        println!("cargo:rustc-link-arg-bins=-Wl,-fixup_chains");
        return;
    }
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
        // WinHTTP (and what it pulls in) loads on the first request, not at
        // start: an idle REPL measured 4.43 -> 4.02 MB working set, 824 -> 712 KB
        // private, start time unchanged; +2.5 KB for the delay-load helper.
        "/DELAYLOAD:winhttp.dll",
        // std imports ProcessPrng for RandomState; nothing in the default
        // build seeds one, so the DLL (and a loader thread) never loads:
        // idle working set another -144 KB.
        "/DELAYLOAD:bcryptprimitives.dll",
        "delayimp.lib",
    ] {
        println!("cargo:rustc-link-arg-bins={arg}");
    }
}
