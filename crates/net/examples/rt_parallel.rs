//! One [`net::Client`], many concurrent requests on [`rt`].
//!
//! ```ignore
//! cargo run -p net --example rt_parallel
//! ```

#![expect(clippy::print_stdout, reason = "example output")]

fn main() -> Result<(), Box<dyn std::error::Error>> {
    rt::Builder::new()
        .qos(qos::Qos::UserInitiated)
        .build()
        .block_on(async {
            let client = net::Client::builder()
                .network_qos(qos::Qos::UserInitiated)
                .http_version(net::HttpVersionPref::Auto)
                .build()?;

            let urls = [
                "https://example.com",
                "https://www.rust-lang.org",
                "https://httpbin.org/get",
            ];

            let mut joins = Vec::with_capacity(urls.len());
            for url in urls {
                let c = client.clone();
                joins.push(rt::spawn(async move {
                    let res = c.send(net::Request::get(url)).await?;
                    let status = res.status;
                    let n = res.bytes().await?.len();
                    Ok::<_, net::NetError>((url, status, n))
                }));
            }

            for j in joins {
                let (url, status, n) = j.await?;
                println!("{url} → {status} ({n} bytes)");
            }
            Ok(())
        })
}
