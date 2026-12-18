#!/usr/bin/env bash
#MISE description="Verify every crate and feature tier compiles cleanly alone and together"
set -euo pipefail

cargo check --locked -p unixd-os --no-default-features
cargo check --locked -p unixd-os --all-features
cargo check --locked -p unixd-protocol --no-default-features
cargo check --locked -p unixd-protocol --all-features
cargo check --locked -p unixd-cache --no-default-features
cargo check --locked -p unixd-cache --all-features
cargo check --locked -p unixd-service --no-default-features
cargo check --locked -p unixd-secrets --no-default-features
cargo check --locked -p unixd-secrets --all-features
cargo check --locked -p unixd-mcp --no-default-features
cargo check --locked -p unixd-mcp --all-features
cargo check --locked -p unixd-tokio --no-default-features
cargo check --locked -p unixd-tokio --all-features
cargo check --locked -p unixd --no-default-features
cargo check --locked -p unixd --no-default-features --features client
cargo check --locked -p unixd --no-default-features --features mux
cargo check --locked -p unixd --no-default-features --features rpc
cargo check --locked -p unixd --no-default-features --features service
cargo check --locked -p unixd --no-default-features --features secrets
cargo check --locked -p unixd --no-default-features --features cache
cargo check --locked -p unixd --no-default-features --features cache-lz4
cargo check --locked -p unixd --no-default-features --features mcp
cargo check --locked -p unixd --no-default-features --features tokio
cargo check --locked -p unixd --no-default-features --features client,tracing
cargo check --locked -p unixd --all-features
