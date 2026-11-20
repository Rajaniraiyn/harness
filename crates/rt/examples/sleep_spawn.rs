//! Minimal `rt` smoke: sleep, spawn and `spawn_blocking` under `rt::run`.

fn main() {
    rt::run(async {
        rt::sleep(std::time::Duration::from_millis(1)).await;
        let a = rt::spawn(async { 1 + 1 });
        let b = rt::spawn_blocking(|| 40);
        assert_eq!(a.await + b.await, 42, "both tasks joined");
    });
}
