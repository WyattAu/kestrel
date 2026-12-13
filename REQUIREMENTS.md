# Requirements: kestrel

## IO lane

Declared per the io-lanes contract (2026-12-13). Lanes: `native-only`,
`io_uring`, `both` (IO behind a trait), `wasm` (pure logic, stdio, clock, fs).
Classification is per workspace member.

| Crate | Lane | Reason |
|-------|------|--------|
| kestrel-core | wasm | Protocol and config logic; tokio sync plus std fs only (WASI-capable), no sockets or threads. |
| kestrel-storage | native-only | sqlx driver and direct fs; no store trait boundary (refactor: extract one to reach `both`). |
| kestrel-sync | native-only | reqwest/rustls network transport; no transport trait boundary. |
| kestrel-crypto | native-only | reqwest/rustls TLS and OAuth network paths. |
| kestrel-engine | wasm | In-process event engine over tokio sync/time; no sockets or threads. |
| kestrel-filter | wasm | Pure regex filtering. |
| kestrel-calcard | native-only | HTTP client (reqwest) for calendar access. |
| kestrel-plugin | native-only | wasmtime JIT host (mmap, threads). |
| kestrel-tui | native-only | Terminal control (crossterm/ratatui) plus fs. |
| kestrel-gui | native-only | winit windowing and event loop. |
| kestrel-mobile | native-only | Platform FFI and tokio runtime. |
| kestrel-budget-check | wasm | CI percentile gate; fs and stdio only (WASI). |
| workspace-hack | native-only | Hakari-generated dependency union; inherits the workspace's native-only crates. |
