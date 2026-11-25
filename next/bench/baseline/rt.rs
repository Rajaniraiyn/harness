//! Serial timer expiry using old main's runtime.

fn main() {
    let args = bench::Args::parse();
    if args.scenario != "timers" {
        bench::unsupported(&args.scenario);
    }
    rt::Runtime::new().block_on(bench::timer_workload::run(
        bench::Sizes::from_env().timers,
        rt::sleep_until,
    ));
}
