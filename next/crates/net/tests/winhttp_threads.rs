//! The WinHTTP thread census, alone in its binary: the census counts every thread of the
//! process, so another test running beside it would be counted too.

#![cfg(all(windows, not(feature = "winsock")))]

use net::{Client, Config, Proxy};

#[test]
fn constructing_a_client_starts_no_threads() {
    let before = testkit::threads().unwrap();
    let clients: Vec<_> = (0..16)
        .map(|_| {
            let config = Config {
                proxy: Proxy::None,
                ..Config::default()
            };
            Client::new(config).expect("WinHTTP client")
        })
        .collect();
    testkit::assert_no_new_threads(&before, "WinHTTP client construction");
    assert_eq!(clients.len(), 16);
}
