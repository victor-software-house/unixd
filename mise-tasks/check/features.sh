#!/usr/bin/env bash
#MISE description="Type-check every crate and feature tier alone and combined"
#MISE env={CARGO_TARGET_DIR = "target/features"}
set -euo pipefail
cargo check --locked -p unixd-cache --all-targets
cargo check --locked -p unixd --no-default-features --all-targets
cargo check --locked -p unixd --no-default-features --features service --all-targets
cargo check --locked -p unixd --no-default-features --features secrets --all-targets
cargo check --locked -p unixd --no-default-features --features tokio --all-targets
cargo check --locked --workspace --all-targets --all-features
