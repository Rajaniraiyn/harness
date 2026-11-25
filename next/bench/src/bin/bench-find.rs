use std::sync::Arc;
use std::time::Instant;

#[path = "../../../src/cli/find/mod.rs"]
#[expect(
    dead_code,
    reason = "the benchmark uses only the CLI's index-loading and search paths"
)]
pub mod find;

fn main() {
    let args = bench::Args::parse();
    let nominal = match args.scenario.as_str() {
        "find_117k" => 117_000,
        "find_1m" => 1_000_000,
        other => bench::unsupported(other),
    };
    let n = bench::scale(nominal, bench::child_arg(4, 1.0));
    let fixture = tempfile::tempdir().expect("fixture directory");
    let git = fixture.path().join(".git");
    std::fs::create_dir(&git).expect("fixture git directory");
    std::fs::write(git.join("index"), index(n)).expect("fixture index");
    let repo = find::Repo::discover(fixture.path())
        .expect("discover fixture")
        .expect("fixture repository");
    let files = Arc::new(repo.load().expect("load fixture index"));
    assert_eq!(
        files.iter().filter(|entry| !entry.is_dir).count(),
        n,
        "fixture index entries"
    );
    drop(fixture);
    let queries = [
        "module handler",
        "runtime f",
        "network shim",
        "config reader",
    ];
    let rounds = bench::scale(20, bench::child_arg(4, 1.0));
    let mut samples = Vec::new();
    let p = bench::Probe::start();
    rt::block_on(async {
        for _ in 0..rounds {
            for query in queries {
                let started = Instant::now();
                let matches = if args.flavor == "work" {
                    let files = Arc::clone(&files);
                    rt::work(rt::Qos::Default, move || search(&files, query))
                        .expect("work submit")
                        .await
                } else {
                    search(&files, query)
                };
                std::hint::black_box(matches);
                samples.push(bench::ns_since(started) / 1000);
            }
        }
    });
    p.finish(samples.len());
    bench::percentiles("search_us", &mut samples);
    bench::report("index_entries", n as f64);
}

fn search(files: &find::Files, query: &str) -> usize {
    let mut scratch = find::Scratch::default();
    let limit = std::num::NonZeroUsize::new(20).expect("limit");
    files.search(query, limit, &mut scratch).fold(0, |n, hit| {
        std::hint::black_box(hit.entry.path);
        n + 1
    })
}

fn index(count: usize) -> Vec<u8> {
    let mut index = b"DIRC".to_vec();
    index.extend(2u32.to_be_bytes());
    index.extend(u32::try_from(count).expect("Git entry count").to_be_bytes());
    for i in 0..count {
        let file = [
            "module_handler",
            "runtime_file",
            "network_shim",
            "config_reader",
        ][i % 4];
        let path = format!("src/group{:08}/crate{:08}/{file}.rs", i / 100, i);
        let mut entry = [0u8; 62];
        entry[24..28].copy_from_slice(&0o100_644u32.to_be_bytes());
        entry[60..62].copy_from_slice(
            &u16::try_from(path.len())
                .expect("path length")
                .to_be_bytes(),
        );
        index.extend(entry);
        index.extend_from_slice(path.as_bytes());
        index.resize(index.len() + 8 - (62 + path.len()) % 8, 0);
    }
    index.extend([0u8; 20]);
    index
}

/// The CLI's modules name each other as `crate::cli::find`.
#[cfg(test)]
mod cli {
    pub use super::find;
}
