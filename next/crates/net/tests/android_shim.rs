//! The committed Android `shim.dex` is intact and built from the committed
//! `Shim.java` (checked on every host, so a stale dex fails CI anywhere).
//!
//! After editing `Shim.java`, regenerate both `shim.dex` and its stamp
//! with an Android SDK (API 34+ platform and build-tools) and a JDK 17+:
//!
//! ```text
//! ANDROID_HOME=/path/to/sdk cargo test -p net --test android_shim -- --ignored regenerate
//! ```
//!
//! (`javac` / `java` from `JAVA_HOME` or `PATH`.) Commit `shim.dex` and
//! `shim.dex.stamp` together with the source change.
//!
//! The committed dex was built with JDK 21 (`javac --release 17`), the `platform-34-ext7_r02`
//! platform and build-tools 34 (`d8`), unpacked from the `dl.google.com/android/repository`
//! zips into `sdk/platforms` and `sdk/build-tools/34.0.0`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Lowest API level with `android.net.http`.
const MIN_API: u32 = 34;

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/android")
}

/// FNV-1a 64 of `Shim.java` with line endings normalized (a checkout with
/// CRLF must stamp alike). Staleness detection, not security.
fn source_stamp() -> String {
    let src = fs::read(dir().join("Shim.java")).expect("read Shim.java");
    let hash = src
        .iter()
        .filter(|&&b| b != b'\r')
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
        });
    format!("fnv1a64:{hash:016x}\n")
}

/// The dex header's Adler-32 (offset 8) over everything after it.
fn dex_intact(dex: &[u8]) -> bool {
    if dex.len() < 0x70 || !dex.starts_with(b"dex\n") {
        return false;
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in &dex[12..] {
        a = (a + u32::from(byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    dex[8..12] == ((b << 16) | a).to_le_bytes()
}

#[test]
fn shim_dex_matches_source() {
    let dex = fs::read(dir().join("shim.dex")).expect("shim.dex is committed");
    assert!(dex_intact(&dex), "shim.dex is not a valid dex file");
    let stamp = fs::read_to_string(dir().join("shim.dex.stamp")).expect("shim.dex.stamp");
    assert_eq!(
        stamp.replace('\r', ""),
        source_stamp(),
        "Shim.java changed since shim.dex was built: regenerate both (see this file's docs)"
    );
}

#[test]
#[ignore = "needs an Android SDK and a JDK; regenerates the committed shim.dex"]
fn regenerate() {
    let sdk = ["ANDROID_HOME", "ANDROID_SDK_ROOT"]
        .into_iter()
        .find_map(env::var_os)
        .map(PathBuf::from)
        .expect("ANDROID_HOME / ANDROID_SDK_ROOT");
    let android_jar = newest(&sdk.join("platforms"), |name| {
        let api: u32 = name.strip_prefix("android-")?.parse().ok()?;
        (api >= MIN_API).then_some(api)
    })
    .map(|d| d.join("android.jar"))
    .filter(|p| p.is_file())
    .expect("platforms/android-34+/android.jar");
    let d8 = newest(&sdk.join("build-tools"), |name| {
        name.split('.')
            .map(|p| p.parse().ok())
            .collect::<Option<Vec<u32>>>()
    })
    .map(|d| d.join("lib").join("d8.jar"))
    .filter(|p| p.is_file())
    .expect("build-tools/*/lib/d8.jar");

    let work = env::temp_dir().join(format!("net-shim-{}", std::process::id()));
    let (classes, out) = (work.join("classes"), work.join("dex"));
    for d in [&classes, &out] {
        fs::create_dir_all(d).expect("work dir");
    }
    run(Command::new(jdk_tool("javac"))
        .args(["-encoding", "UTF-8", "--release", "17", "-Xlint:-options"])
        .arg("-classpath")
        .arg(&android_jar)
        .arg("-d")
        .arg(&classes)
        .arg(dir().join("Shim.java")));
    let mut class_files: Vec<PathBuf> = fs::read_dir(classes.join("org/rustnet"))
        .expect("classes")
        .map(|e| e.expect("entry").path())
        .filter(|p| p.extension().is_some_and(|x| x == "class"))
        .collect();
    class_files.sort();
    run(Command::new(jdk_tool("java"))
        .arg("-cp")
        .arg(&d8)
        .args(["com.android.tools.r8.D8", "--release", "--min-api"])
        .arg(MIN_API.to_string())
        .arg("--lib")
        .arg(&android_jar)
        .arg("--output")
        .arg(&out)
        .args(&class_files));
    let dex = fs::read(out.join("classes.dex")).expect("classes.dex");
    assert!(dex_intact(&dex), "d8 wrote an invalid dex");
    fs::write(dir().join("shim.dex"), dex).expect("write shim.dex");
    fs::write(dir().join("shim.dex.stamp"), source_stamp()).expect("write stamp");
    let _ = fs::remove_dir_all(&work);
}

/// Child directory with the greatest key (API level, build-tools version).
fn newest<K: Ord>(dir: &Path, key: impl Fn(&str) -> Option<K>) -> Option<PathBuf> {
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| Some((key(e.file_name().to_str()?)?, e.path())))
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, p)| p)
}

/// `bin` from `JAVA_HOME/bin`, else as found on `PATH`.
fn jdk_tool(bin: &str) -> PathBuf {
    env::var_os("JAVA_HOME")
        .map(|home| PathBuf::from(home).join("bin").join(bin))
        .filter(|p| p.with_extension(env::consts::EXE_EXTENSION).is_file())
        .unwrap_or_else(|| PathBuf::from(bin))
}

fn run(cmd: &mut Command) {
    let status = cmd.status().expect("spawn tool");
    assert!(status.success(), "{cmd:?}: {status}");
}
