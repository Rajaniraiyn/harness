#!/bin/sh -e
# This harness's sources with parity.blood for an entry, and the Rust side.
to=build/parity; mkdir -p $to/src
cp src/*.blood parity/parity.blood $to/src/; rm -f $to/src/main.blood $to/src/*_tests.blood
sed 's/harness\.main/harness.parity.main/; s/^    caps: .*/    caps: [.Env, .Stdio]/; /^    test_/d; /Batch { name: "tests"/d' package.blood > $to/package.blood
cp package.lock $to/
(cd $to && blood build harness.parity.main --opt 2 --lto off -o run)
cargo build --release --quiet --manifest-path parity/rust/Cargo.toml
