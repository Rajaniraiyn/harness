//! `#[rt::main]` in a consumer that renamed the dependency (`crate = path`).

extern crate rt as runtime;

#[runtime::main(crate = runtime)]
async fn main() {
    runtime::sleep(std::time::Duration::from_millis(1)).await;
    assert_eq!(
        runtime::spawn(async { 2 }).await,
        2,
        "spawned through the renamed path"
    );
}
