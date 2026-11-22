//! Platform binary hardening: Windows/MSVC manifest + delay-load; macOS
//! `dead_strip` / export hiding. No-op elsewhere.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if os == "macos" {
        // Drop unused system dylibs (libiconv.2.dylib pulled by std, plus
        // Foundation.framework which `net` loads lazily on first session).
        println!("cargo:rustc-link-arg-bins=-Wl,-dead_strip_dylibs");
        // No plugins / dylib clients: hide every global so dead_strip and the
        // exports trie stay minimal (measured: LC_DYLD_EXPORTS_TRIE shrinks).
        println!("cargo:rustc-link-arg-bins=-Wl,-no_exported_symbols");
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
        // The loader resolves implicit imports from System32 only (no DLL
        // planting from cwd/PATH). Delay loads follow it only as far as the
        // delay helper passes the image's DependentLoadFlags on: not verified
        // here, so the delay-loaded DLLs below are not covered by this claim.
        "/DEPENDENTLOADFLAG:0x800",
        // No COFF group table (the POGO debug-directory entry, ~1 KB):
        // only size tools and MSVC PGO read it, never the loader.
        "/NOCOFFGRPINFO",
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
    // The Winsock stack loads its DLLs on first use, not at start: sockets
    // (ws2_32) on the first connect or lookup, SChannel (secur32) and
    // certificate checks (crypt32) on the first TLS handshake, BCrypt on the
    // first HTTP/3 or WebSocket connection.
    if std::env::var_os("CARGO_FEATURE_WINSOCK").is_some() {
        for dll in ["ws2_32.dll", "secur32.dll", "crypt32.dll", "bcrypt.dll"] {
            println!("cargo:rustc-link-arg-bins=/DELAYLOAD:{dll}");
        }
    }
}
