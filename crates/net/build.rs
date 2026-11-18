//! Android only: `src/platform/android/Shim.java` → `$OUT_DIR/shim.dex`.
//!
//! No network access and nothing written outside `OUT_DIR`. Sources, in order:
//!
//! 1. `NET_ANDROID_DEX=/path/to/shim.dex` — a prebuilt dex, copied verbatim
//!    (reproducible / offline CI).
//! 2. Local toolchain: `javac` (`JAVA_HOME` or `PATH`), and from
//!    `ANDROID_HOME` / `ANDROID_SDK_ROOT`: `platforms/android-<N≥34>/android.jar`
//!    plus `build-tools/<ver>/lib/d8.jar`.
//!
//! An explicit `NET_ANDROID_DEX` that cannot be read or is not a dex fails the
//! build. Without either source the script emits a `cargo:warning` and writes
//! an empty placeholder, so `cargo check` / clippy work anywhere; at runtime
//! the backend then skips `HttpEngine` and uses `HttpURLConnection`.
//!
//! Shipping builds set `NET_ANDROID_REQUIRE_DEX=1`: a missing SDK / dex is
//! then a build error instead of a silent `HttpURLConnection`-only binary.
//!
//! Regenerate a prebuilt dex: `cargo build -p net --target aarch64-linux-android`
//! with the SDK installed, then copy `$OUT_DIR/shim.dex`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const MIN_API: u32 = 34;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=NET_ANDROID_DEX");
    println!("cargo:rerun-if-env-changed=NET_ANDROID_REQUIRE_DEX");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("android") {
        return;
    }
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let shim = manifest.join("src/platform/android/Shim.java");
    println!("cargo:rerun-if-changed={}", shim.display());
    for key in ["JAVA_HOME", "ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        println!("cargo:rerun-if-env-changed={key}");
    }

    let required =
        env::var_os("NET_ANDROID_REQUIRE_DEX").is_some_and(|v| !v.is_empty() && v != "0");
    let dex = match env::var_os("NET_ANDROID_DEX") {
        Some(path) => {
            // An explicit artifact is never replaced by the fallback.
            println!("cargo:rerun-if-changed={}", Path::new(&path).display());
            match fs::read(&path)
                .map_err(|e| e.to_string())
                .and_then(validate)
            {
                Ok(dex) => dex,
                Err(e) => panic!("NET_ANDROID_DEX={}: {e}", Path::new(&path).display()),
            }
        }
        None => match build_dex(&shim, &out).and_then(validate) {
            Ok(dex) => dex,
            Err(e) if required => {
                panic!("NET_ANDROID_REQUIRE_DEX is set: HttpEngine shim not built ({e})")
            }
            Err(e) => {
                println!(
                    "cargo:warning=net: HttpEngine shim not built ({e}); Android requests will \
                     use HttpURLConnection (NET_ANDROID_REQUIRE_DEX=1 makes this an error)"
                );
                Vec::new()
            }
        },
    };
    fs::write(out.join("shim.dex"), dex).expect("write shim.dex");
}

fn validate(dex: Vec<u8>) -> Result<Vec<u8>, String> {
    if dex.len() >= 8 && dex.starts_with(b"dex\n") {
        Ok(dex)
    } else {
        Err("not a dex file".into())
    }
}

fn build_dex(shim: &Path, out: &Path) -> Result<Vec<u8>, String> {
    let sdk = ["ANDROID_HOME", "ANDROID_SDK_ROOT"]
        .into_iter()
        .find_map(|k| env::var_os(k).map(PathBuf::from))
        .ok_or("ANDROID_HOME / ANDROID_SDK_ROOT not set")?;
    let android_jar = newest(&sdk.join("platforms"), |name| {
        let api: u32 = name.strip_prefix("android-")?.parse().ok()?;
        (api >= MIN_API).then_some(api)
    })
    .map(|dir| dir.join("android.jar"))
    .filter(|p| p.is_file())
    .ok_or_else(|| format!("no platforms/android-{MIN_API}+ in {}", sdk.display()))?;
    let d8 = newest(&sdk.join("build-tools"), version_key)
        .map(|dir| dir.join("lib").join("d8.jar"))
        .filter(|p| p.is_file())
        .ok_or_else(|| format!("no build-tools/*/lib/d8.jar in {}", sdk.display()))?;
    let javac = jdk_tool("javac")?;
    let java = jdk_tool("java")?;

    let work = out.join("shim");
    let classes = work.join("classes");
    let dex_dir = work.join("dex");
    for d in [&classes, &dex_dir] {
        let _ = fs::remove_dir_all(d);
        fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }

    run(
        Command::new(javac)
            .args(["-encoding", "UTF-8", "--release", "17", "-Xlint:-options"])
            .arg("-classpath")
            .arg(&android_jar)
            .arg("-d")
            .arg(&classes)
            .arg(shim),
        "javac",
    )?;
    let mut class_files = Vec::new();
    for ent in fs::read_dir(classes.join("org/rustnet")).map_err(|e| format!("classes: {e}"))? {
        let path = ent.map_err(|e| e.to_string())?.path();
        if path.extension().is_some_and(|x| x == "class") {
            class_files.push(path);
        }
    }
    class_files.sort();
    run(
        Command::new(java)
            .arg("-cp")
            .arg(&d8)
            .args(["com.android.tools.r8.D8", "--release", "--min-api"])
            .arg(MIN_API.to_string())
            .arg("--lib")
            .arg(&android_jar)
            .arg("--output")
            .arg(&dex_dir)
            .args(&class_files),
        "d8",
    )?;
    fs::read(dex_dir.join("classes.dex")).map_err(|e| format!("classes.dex: {e}"))
}

/// Child directory with the greatest key (e.g. API level, build-tools version).
fn newest<K: Ord>(dir: &Path, key: impl Fn(&str) -> Option<K>) -> Option<PathBuf> {
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| Some((key(e.file_name().to_str()?)?, e.path())))
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, p)| p)
}

/// `34.0.0` → `[34, 0, 0]`; non-numeric names (e.g. `35.0.0-rc1`) are skipped.
fn version_key(name: &str) -> Option<Vec<u32>> {
    name.split('.')
        .map(|p| p.parse().ok())
        .collect::<Option<Vec<u32>>>()
}

fn jdk_tool(bin: &str) -> Result<PathBuf, String> {
    let exe = if cfg!(windows) {
        format!("{bin}.exe")
    } else {
        bin.to_owned()
    };
    if let Some(home) = env::var_os("JAVA_HOME") {
        let p = PathBuf::from(home).join("bin").join(&exe);
        if p.is_file() {
            return Ok(p);
        }
    }
    env::var_os("PATH")
        .and_then(|path| {
            env::split_paths(&path).find_map(|d| {
                let p = d.join(&exe);
                p.is_file().then_some(p)
            })
        })
        .ok_or_else(|| format!("{bin} not found (JAVA_HOME / PATH)"))
}

fn run(cmd: &mut Command, label: &str) -> Result<(), String> {
    let st = cmd.status().map_err(|e| format!("{label}: {e}"))?;
    if st.success() {
        Ok(())
    } else {
        Err(format!("{label}: {st}"))
    }
}
