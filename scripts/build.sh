#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p out
rustup target add aarch64-unknown-linux-musl
cargo build --locked --release --bin sandbox --bin pool --bin litevm --bin litevm-build
cargo build --locked --release --bin guest --target aarch64-unknown-linux-musl
swiftc -O apple/VM.swift -o target/release/vm-bridge
codesign --force -s - --entitlements apple/vz.plist target/release/vm-bridge
target/release/litevm-build initrd
