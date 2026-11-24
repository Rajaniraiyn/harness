//! Link `msquic.lib` from `MSQUIC_LIB_DIR` (the bench's `build.rs` creates it).
fn main() {
    if let Some(dir) = std::env::var_os("MSQUIC_LIB_DIR") {
        println!("cargo:rustc-link-search=native={}", dir.to_string_lossy());
    }
    println!("cargo:rerun-if-env-changed=MSQUIC_LIB_DIR");
}
