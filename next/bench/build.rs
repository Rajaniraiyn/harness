//! Windows/MSVC: every bench binary embeds the product's manifest (`harness.manifest`,
//! as `harness.exe` does: segment heap, UTF-8 code page), so each system under test
//! runs with the heap and process settings it would have inside the product. The heap
//! matters most for the long soaks: under the legacy NT heap, mid-size free blocks
//! fragment and stay committed as connections come and go, which reads as slow
//! private-bytes growth (no live allocation grows). Shared by the side workspaces
//! (`build = "../build.rs"`).

use std::path::Path;

fn main() {
    // `file!()`: `build.rs` here, `../build.rs` from a side workspace.
    println!("cargo:rerun-if-changed={}", file!());
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if os != "windows" || env != "msvc" {
        return;
    }
    let dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let Some(manifest) = Path::new(&dir)
        .ancestors()
        .map(|d| d.join("harness.manifest"))
        .find(|m| m.is_file())
    else {
        println!("cargo:warning=harness.manifest not found: bench binaries use the default heap");
        return;
    };
    println!("cargo:rerun-if-changed={}", manifest.display());
    for arg in [
        "/MANIFEST:EMBED".to_owned(),
        format!("/MANIFESTINPUT:{}", manifest.display()),
        "/MANIFESTUAC:NO".to_owned(),
    ] {
        println!("cargo:rustc-link-arg-bins={arg}");
    }
}
