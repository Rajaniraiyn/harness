//! Baseline: an empty std binary (floor for size and startup).

fn main() {
    std::hint::black_box(bench::Args::parse());
}
