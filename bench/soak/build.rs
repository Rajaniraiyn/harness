//! `SOAK_SEGMENT_HEAP=1`: embed the product's manifest (segment heap), like `harness.exe`.

fn main() {
    println!("cargo:rerun-if-env-changed=SOAK_SEGMENT_HEAP");
    if std::env::var("SOAK_SEGMENT_HEAP").is_ok_and(|v| v == "1") {
        let manifest =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../harness.manifest");
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}", manifest.display());
        println!("cargo:rustc-link-arg-bins=/MANIFESTUAC:NO");
    }
}
