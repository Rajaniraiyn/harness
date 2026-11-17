//! Android-only: `Shim.java` + `android.jar` → `$OUT_DIR/shim.dex`. No-op elsewhere.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=TARGET");
    if !env::var("TARGET").unwrap_or_default().contains("android") {
        return;
    }

    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let shim = manifest.join("src/platform/android/Shim.java");
    println!("cargo:rerun-if-changed={}", shim.display());
    println!("cargo:rerun-if-env-changed=JAVA_HOME");
    println!("cargo:rerun-if-env-changed=ANDROID_HOME");
    println!("cargo:rerun-if-env-changed=ANDROID_SDK_ROOT");

    if let Err(e) = build_dex(&shim) {
        panic!("net android shim: {e}");
    }
}

fn build_dex(shim: &Path) -> Result<(), String> {
    if !shim.is_file() {
        return Err(format!("missing {}", shim.display()));
    }
    let out = PathBuf::from(env::var("OUT_DIR").map_err(|e| e.to_string())?);
    let work = out.join("shim");
    let classes = work.join("classes");
    let dex_dir = work.join("dex");
    for d in [&classes, &dex_dir] {
        let _ = fs::remove_dir_all(d);
        fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }

    let android_jar = android_jar()?;
    let javac = jdk("javac")?;
    let java = jdk("java")?;

    run(
        Command::new(&javac)
            .args([
                "-encoding",
                "UTF-8",
                "-source",
                "17",
                "-target",
                "17",
                "-Xlint:-options",
            ])
            .arg("-classpath")
            .arg(&android_jar)
            .arg("-d")
            .arg(&classes)
            .arg(shim),
        "javac",
    )?;

    // Shim.java → Shim.class + Shim$Callback.class + Shim$Upload.class
    let class_root = classes.join("org/rustnet");
    let class_list: Vec<PathBuf> = [
        "Shim.class",
        "Shim$Callback.class",
        "Shim$Upload.class",
        "Shim$Ws.class",
    ]
    .into_iter()
    .map(|n| class_root.join(n))
    .collect();
    for p in &class_list {
        if !p.is_file() {
            return Err(format!("missing {}", p.display()));
        }
    }

    let r8 = cached(
        "r8-9.5.29.jar",
        "https://maven.google.com/com/android/tools/r8/9.5.29/r8-9.5.29.jar",
        1_000_000,
    )?;
    run(
        Command::new(&java)
            .arg("-cp")
            .arg(&r8)
            .args([
                "com.android.tools.r8.D8",
                "--release",
                "--min-api",
                "34",
                "--lib",
            ])
            .arg(&android_jar)
            .arg("--output")
            .arg(&dex_dir)
            .args(&class_list),
        "d8",
    )?;

    let dex = fs::read(dex_dir.join("classes.dex")).map_err(|e| format!("dex: {e}"))?;
    if dex.len() < 8 || &dex[..4] != b"dex\n" {
        return Err("bad dex".into());
    }
    fs::write(out.join("shim.dex"), &dex).map_err(|e| e.to_string())?;
    eprintln!("net android: shim.dex {} bytes", dex.len());
    Ok(())
}

fn android_jar() -> Result<PathBuf, String> {
    for key in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Ok(root) = env::var(key)
            && let Some(jar) = newest_jar(Path::new(&root).join("platforms"))
        {
            return Ok(jar);
        }
    }
    cached(
        "android-34.jar",
        "https://github.com/Sable/android-platforms/raw/master/android-34/android.jar",
        5_000_000,
    )
}

fn newest_jar(platforms: PathBuf) -> Option<PathBuf> {
    let mut best: Option<(u32, PathBuf)> = None;
    for ent in fs::read_dir(platforms).ok()?.flatten() {
        let name = ent.file_name();
        let api = name
            .to_string_lossy()
            .strip_prefix("android-")?
            .parse()
            .ok()?;
        if api < 34 {
            continue;
        }
        let jar = ent.path().join("android.jar");
        if jar.is_file() && best.as_ref().is_none_or(|(a, _)| api > *a) {
            best = Some((api, jar));
        }
    }
    best.map(|(_, p)| p)
}

fn cached(name: &str, url: &str, min: u64) -> Result<PathBuf, String> {
    let dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap())
        .join("../../target/net-android-tools");
    fs::create_dir_all(&dir).ok();
    let path = dir.join(name);
    if path.is_file() && path.metadata().map(|m| m.len() > min).unwrap_or(false) {
        return Ok(path);
    }
    eprintln!("net android: fetching {name}");
    let st = Command::new("curl")
        .args(["-fsSL", "-o"])
        .arg(&path)
        .arg(url)
        .status()
        .map_err(|e| format!("curl {name}: {e}"))?;
    if !st.success() || path.metadata().map(|m| m.len() <= min).unwrap_or(true) {
        let _ = fs::remove_file(&path);
        return Err(format!("fetch {name} failed"));
    }
    Ok(path)
}

fn run(cmd: &mut Command, label: &str) -> Result<(), String> {
    let st = cmd.status().map_err(|e| format!("{label}: {e}"))?;
    if st.success() {
        Ok(())
    } else {
        Err(format!("{label}: {st}"))
    }
}

fn jdk(bin: &str) -> Result<PathBuf, String> {
    if let Ok(home) = env::var("JAVA_HOME") {
        let p = PathBuf::from(home).join("bin").join(bin);
        if p.is_file() {
            return Ok(p);
        }
    }
    env::var_os("PATH")
        .and_then(|path| {
            env::split_paths(&path).find_map(|d| {
                let p = d.join(bin);
                p.is_file().then_some(p)
            })
        })
        .ok_or_else(|| format!("{bin} not found (mise java / JAVA_HOME)"))
}
