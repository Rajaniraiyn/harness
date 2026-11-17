//! Minimal `rt` smoke: sleep, spawn, `spawn_blocking` via `#[rt::main]`.

#[rt::main]
async fn main() {
    rt::sleep(std::time::Duration::from_millis(1)).await;
    let a = rt::spawn(async { 1 + 1 });
    let b = rt::spawn_blocking(|| 40);
    assert_eq!(a.await + b.await, 42, "both tasks joined");
}
