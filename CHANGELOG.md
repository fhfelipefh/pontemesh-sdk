# Changelog

## Unreleased

### Breaking

- Peer protocol is now `/pontemesh/fragment/3`. Peers on 0.4.x cannot exchange
  fragments with this version and fall back to their other sources.

### Fixes

- Fragment bytes travel as a CBOR byte string. They were sent as a list of
  integers, which made a 1 MiB fragment take about 1.9 MiB on the wire.
- Transfers from peers are reported to the Origin, so it can account for
  peer offload. The server needs no change.

## 0.4.1

- Fix: a peer stopped answering after 64 requests in one second, so downloads
  of small fragments fell back to the Origin. The per-requester limit is now
  256 MiB/s of uploaded data, with a 4096 requests/s ceiling against floods.

## 0.4.0

### Breaking

- Peer protocol is now `/pontemesh/fragment/2`; it does not talk to older SDKs.
- Needs an Origin that lists `peerId`/`transport` for peer sources and offers the peer authorization route.
- A `Libp2pTransport` created directly serves nobody until `set_authorizer` is called.
- `Manifest` gained `merkle_root` and `P2pConfig` gained `request_timeout`.

### Features

- Fragment maps exchanged between peers, mDNS discovery of LAN addresses, Merkle root check of the manifest.
- Peer response timeout of 1.5 s by default (was 5 s per request, 10 s to connect).

### Fixes

- Clients holding different access packages can now serve each other.
- A peer that fails is now tried after every other source for 30 seconds, instead of being retried first for every following fragment.
- A peer that serves a fragment with a wrong SHA-256 is no longer used for the rest of that transfer.

## 0.3.1

### Security Hardening & Improvements

- **Security Dependency Upgrades**:
  - Upgraded `rustls` to `0.23.46` (mitigating GHSA-2mjx-qc3c-rqvc / RUSTSEC-2026-0285).
  - Upgraded `libp2p` to `0.57.1`, updating `libp2p-yamux` to `0.48.0` using `yamux 0.14.1` (mitigating CVE-2026-32314 / GHSA-vxx9-2994-q338) and `libp2p-dns` with `hickory-resolver` / `hickory-proto` to `0.26.3` (mitigating GHSA-5j98-2g5x-46v6 and GHSA-3v94-mw7p-v465).
  - Upgraded `tokio` to `1.54.1`.
- **Network Timeouts & Slowloris Mitigation**:
  - Configured explicit connection (10s) and request (30s Origin, 60s fragment) timeouts on all HTTP client instances (`HttpOriginClient` and `HttpSourceClient`).
  - Added `with_timeouts(connect_timeout, request_timeout)` to `PontemeshClientConfig` for granular developer control.
  - Mitigates Denial-of-Service and hanging threads caused by stalled or unresponsive Origin / replica HTTP connections.
- **Libp2p P2P Rate Limiting & Resource Protection**:
  - Implemented per-peer sliding window request rate limiting (`MAX_REQUESTS_PER_PEER_PER_WINDOW = 64/s`) to prevent malicious peer request flooding and bandwidth exhaustion.
  - Implemented bounded fragment cache limit (`MAX_STORED_FRAGMENTS = 10_000`) in local P2P store to protect against memory exhaustion.
- **Automated Security Verification**:
  - Integrated all malicious peer attack tests (`libp2p_malicious_peer.rs`, `libp2p_mesh_simulation.rs`, `libp2p_traffic_reduction.rs`) into default test suite (`cargo test`) by removing `#[ignore]` flags.
  - Ensures continuous automated verification of SHA-256 hash corruption rejection, wrong peer ID rejection, replayed nonce prevention, and oversized payload rejections in CI and release pipelines.

## 0.3.0

### Added

- **Runtime Resource Suspension**: Added `suspend()`, `resume()`, `set_active(bool)`, `is_active()`, and `is_suspended()` to `Client` and `OriginClient`. Disables network operations, terminates libp2p background worker threads, releases listening sockets, and drops manifest and fragment memory caches, freeing memory and CPU when the client is idle.
- **Allowed Directory Sandboxing**: Added `add_allowed_directory` and `clear_allowed_directories` to configure path whitelists. Enforces strict boundary checks preventing any writes, temporary files, or downloads outside developer-authorized local folders.
- **Security Hardening & Backdoor Prevention**:
  - Full SHA-256 cryptographic verification for every fragment against Origin manifests.
  - Strict path normalization and path traversal rejection (`../`, absolute paths, Windows drive escapes, symlink traversal, and null byte injection).
  - Isolated state: suspended mode ensures zero listening ports and zero network activity.
- **Software Release Versioning**: Version comparison, semantic versioning rules, and launcher application credentials compatibility.
- **Language Bindings Updated**: C ABI (`pontemesh_sdk.h`), C++ wrapper (`pontemesh_sdk.hpp`), and C# / Unity (`PontemeshSdk.cs`) support suspension controls, directory whitelisting, and new status codes (`PONTEMESH_SUSPENDED`, `PONTEMESH_PATH_NOT_ALLOWED`).
- **Error Codes**: Added `PontemeshError::Suspended` and `PontemeshError::PathNotAllowed`.

## 0.2.2

### Changed

- Migrated `libp2p` dependency from git (rev-pinned `v0.57.0-dev`) to published
  `v0.56.0` on crates.io, enabling crate publication.
- Added crates.io metadata (`description`, `keywords`, `categories`, `readme`)
  to `pontemesh-sdk-core`.
- Internal crates (`pontemesh-sdk-c`, `pontemesh-live-client`, `p2p-bench`)
  marked as `publish = false`.

### Added

- Automated `cargo publish` to crates.io in the SDK release workflow
  (`workflow_dispatch`). Pre-release versions are skipped.

## 0.1.0-rc.1

Initial public release candidate.

### Added

- Native Rust core for Ponte Mesh object synchronization.
- C ABI for native integration.
- C header for C/C++ consumers.
- C# P/Invoke binding.
- Unity binding documentation and wrapper layout.
- C++ RAII wrapper over the C ABI.
- libp2p P2P transport using real `PeerId`.
- Noise secure channel.
- Yamux multiplexing.
- request-response CBOR fragment transfer.
- SHA-256 fragment and object validation.
- Origin fallback for unavailable or invalid peer fragments.
- Production P2P benchmark with Origin-only, single-seeder, mesh, and fallback
  scenarios.
- Production, stress, and soak benchmark scripts.

