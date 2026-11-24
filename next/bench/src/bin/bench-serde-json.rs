fn main() {
    let args = bench::Args::parse();
    if args.scenario != "json" {
        bench::unsupported(&args.scenario);
    }
    let count = bench::Sizes::from_args().seq;
    let probe = bench::Probe::start();
    for i in 0..count {
        let event = format!(r#"{{"index":{i},"content":"example delta","usage":{{"tokens":3}}}}"#);
        let value: serde_json::Value = serde_json::from_str(&event).expect("valid JSON");
        std::hint::black_box(value);
    }
    probe.finish(count);
}
