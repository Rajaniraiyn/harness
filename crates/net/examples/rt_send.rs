//! Drive `net` with `rt` (BYOR — same Client API works under Tokio too).
//!
//! ```ignore
//! cargo run -p net --example rt_send
//! ```

#![expect(clippy::print_stdout, reason = "example output")]

fn main() -> Result<(), Box<dyn std::error::Error>> {
    rt::run(async {
        let client = net::Client::new()?;
        let res = client
            .send(net::Request::get("https://example.com"))
            .await?;
        println!("status {}", res.status);
        Ok(())
    })
}
