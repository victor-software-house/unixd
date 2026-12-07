# Proposal: Rebuild `unixd` as a Modular 7-Crate Workspace

Ledger row: `UXD-011` in [`tasks.yaml`][tasks].

## Why

A full source audit of `unixd 0.0.6` and `unixd-cache 0.0.3` against real persistent-session, secret-caching, socket-activated, and CLI-cache consumers uncovered eight runtime defects and major structural drift:

1. **Runtime defects in `0.0.6`:**
   - `Mux::pump_outbound` livelocks at 100% CPU when one client's socket returns `WouldBlock` while another client is idle.
   - `SessionClient::recv` calls `read_blocking_exact` with 1-byte `read()` and `set_read_timeout()` syscalls per byte (over 2 million syscalls per 1 MiB frame).
   - `ReconnectingLink::pump` discards `PumpEnd::Stop` from `thread::scope`, sleeps uninterruptibly on backoff, and detaches its thread with no `JoinHandle`.
   - `HubHandle::send_matching`, `HubHandle::offer_coalesced`, and `AsyncSingleFlight::run` invoke user closures or futures while keeping internal mutexes locked.
   - `AutoStart::spawn_and_wait`, `wait_for_release`, and `wait_for_workers` leak detached threads or unreaped child processes, and `AutoStart` ignores caller deadlines and drops child stderr.
   - `serve_listener_async` spawns unbounded Tokio tasks and leaks `tokio_util::sync::CancellationToken` in its public signature.
   - `ListenerSource::Activated` does not verify that stdin is a private `0600` socket in a `0700` user-owned directory.
   - `raise_nofile_limit` hardcodes `10_240` on macOS instead of reading `kern.maxfilesperproc`, `bind_private_socket` uses Rust's default listen backlog of 128, `SingleFlight` uses `catch_unwind` as control flow, and `Shutdown` leaks closed waker sockets.
2. **Missing consumer capabilities:**
   - Safe `RuntimeDir` resolution with automatic `sun_path` fallback and `SocketKey` multi-instance socket listing.
   - `ProtocolRange { min, max }` version negotiation and structured handshake `Refusal`.
   - Pluggable `FrameCodec` (`NdjsonCodec` default plus `LengthPrefixedCodec` for binary protocols).
   - Native async `RpcClient` alongside sync `RpcClient`, unified `Shutdown`, `InstallOptions::env`, epoch-fenced `SecretStore` with `Clock` injection, single-pass `unixd-cache` decode, and optional `tracing` events.
3. **Workspace coupling and duplication:**
   - Thin clients currently pull `signal-hook` and server code; `unixd` and `unixd-cache` duplicate 60 lines of duration parsing, private directory validation, and verified `flock` loops; split crate versions invite Cargo `0.0.x` diamond mismatches.

## What Changes

Split the workspace into seven cohesive crates unified at one workspace version (`0.0.6` bumped to `0.0.7` via `patch!`), using `unixd` as the bare facade:

1. `unixd-os`: shared OS, socket, runtime directory, lock, child-launch, hardening, clock, shutdown, and duration primitives (`rustix` only; optional `serde`, `tracing`).
2. `unixd-protocol`: `Protocol`, `ProtocolRange`, `Hello`/`HelloReply`/`Refusal`, RPC envelopes, `FrameCodec` (`NdjsonCodec` + `LengthPrefixedCodec`), 64 KiB buffered `FrameStream`, non-blocking `FrameBuffer`, and `Limits`/`Lifecycle`.
3. `unixd-cache`: bounded on-disk cache built on `unixd-os` with single-pass `RawValue` decode and no `Arc` in public signatures.
4. `unixd-service`: `launchd` and `systemd --user` unit installation with `env` and `working_dir`, plus verified stdin activation.
5. `unixd-secrets`: in-memory zeroized `SecretStore` with `Epoch` fencing, keyed batch clear, injected `Clock`, and `#[doc(no_inline)]` re-exports.
6. `unixd-tokio`: async `RpcServer` (`Semaphore`-bounded, unified `Shutdown`), native `AsyncRpcClient`, lock-safe `AsyncSingleFlight`, and `AsyncFrameStream`.
7. `unixd`: bare facade re-exporting leaves behind additive features (`client`, `mux`, `rpc`, `service`, `secrets`, `cache`, `tokio`, `tracing`) with fixed sync engines, `cargo-deny` `wrappers`, `check:size`, `check:runtime-free`, and full `docs.rs` landing pages.

[tasks]: ../../../../tasks.yaml
