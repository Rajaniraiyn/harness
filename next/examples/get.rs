//! One GET on the SDK's own `block_on`: prints the status and the body's length.
//!
//! Run with `cargo run --example get [URL]` (default `https://example.com`).

#![expect(clippy::print_stdout, reason = "an example reports on stdout")]

use harness::{
    net::{Client, Config, Request},
    next, rt,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "https://example.com".to_owned());
    rt::block_on(async {
        let client = Client::new(Config::default())?;
        let response = client.send(Request::get(url.as_str())?).await?;
        let status = response.status;
        let mut body = response.body;
        let mut length = 0;
        while let Some(chunk) = next(&mut body).await {
            length += chunk?.len();
        }
        println!("{status}: {length} bytes");
        Ok(())
    })
}
