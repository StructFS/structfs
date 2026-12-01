# Platform and feature contracts

The published 0.4.0 and 0.5.0 releases (0.5.0 verified against the registry
on 2026-11-30) and 0.6.0 (this checkout; its crates carry version 0.6.0 but
are not yet published) all keep
portable schemas and cancellation independent of native executor features.
The table's "Selection" column names the 0.5 and 0.6 crates and facade features; the
"0.4.0 (published)" column gives what differs in the published release.
Native support is checked on Linux and macOS in release CI. Browser
compilation targets `wasm32-unknown-unknown`; a compile check does not claim
browser support for OS I/O or native Wasmtime execution.

| Surface | Native host | Browser-shared build | Selection (0.5.0, 0.6.0) | 0.4.0 (published) |
| --- | --- | --- | --- | --- |
| Core paths, values, patterns, wrappers | Yes | Yes | `structfs-core-store`; `async` enables both async trait families | Same |
| Typed Serde and codecs | Yes | Yes | `structfs-serde-store`; `async` adds borrowing and detached helpers | Same |
| Facade core/typed/async | Yes | Yes | `structfs`, defaults disabled, `typed,async` | Facade feature `serde` instead of `typed` |
| Cancellation, gates, streams, handle stores, `Page` | Yes | Yes | `structfs-service`, defaults disabled (`structfs_service::handles`), or facade `service` | `structfs-handles` with `default-features = false` (its default `sync-bridge` feature is native); no facade feature |
| Service routing, owners, adapters, owned tails | Yes | No | `structfs-service` `runtime` (enabled by default), or facade `service-runtime` | `structfs-service`, or facade `service` |
| Revisioned-state protocol and capability-profile schemas | Yes | Yes | `structfs-state`, defaults disabled (profiles at `structfs_state::profiles`) | `structfs-state` and `structfs-profiles`, defaults disabled |
| State provider and profile host (`Profiled`, sessions, operations) | Yes | No | `structfs-state` `runtime` (enabled by default), or facade `state` | `structfs-state` `service` and `structfs-profiles` `host`, or facade `state`/`profiles` |
| HTTP request/response/status schemas | Yes | Yes | `structfs-http`, defaults disabled, or facade `net` | `structfs-http`, defaults disabled; the facade `http` feature enables `blocking` |
| HTTP stores and BlockingReqwestExecutor | Yes | No | HTTP `blocking` (enabled by default), or facade `net-blocking`; includes native executor | HTTP `blocking`, or facade `http`; the executor is `ReqwestExecutor` |
| HTTP streaming executor | Yes | No | HTTP `streaming`, or facade `net-streaming` | HTTP `streaming`, or facade `http-streaming` |
| `structfs.network` profile, `MemoryNetwork`, `Switch`, `Policy`, `Union`, `Resume`, conformance | Yes | Yes | `structfs-net`, no default features, or facade `network` | Not in 0.4.0 |
| Network host edge (Tokio TCP/UDP) | Yes | No | `structfs-net` `edge`, or facade `network-edge` | Not in 0.4.0 |
| Featherweight guest SDK | Guest target | Yes | `featherweight-guest`, no default features; `reference-guest`, `value-codecs`, `state` (state client and profile schemas); combinations checked by the archive gate | Default feature `reference-guest`; profile schemas behind a separate `profiles` feature |
| Featherweight runtime and service cleanup example | Yes | No native-runtime support promised | `featherweight-runtime`; keep the selected Tokio runtime alive through engine ticking and retained cleanup | Same |

Use target-specific dependencies for native host functionality in a shared
crate. On 0.5.0 the split is reachable through the facade alone (0.6.0 keeps
the same features; it is not yet published, so until it is, consume this
checkout by `path` or `git`):

```toml
[dependencies]
structfs = { version = "0.5.0", default-features = false, features = ["typed", "async", "net", "service"] }

[target.'cfg(not(target_arch = "wasm32"))'.dependencies]
structfs = { version = "0.5.0", features = ["net-blocking", "service-runtime"] }
```

`tests/portable` consumes exactly this profile (its `native` feature enables
`structfs/net-blocking` and `structfs/service-runtime`). Without the facade,
the portable selection is
`structfs-service = { version = "0.5.0", default-features = false }`, and native
hosts add `features = ["runtime"]` (the default). Cargo features are additive:
`default-features = false` on one dependency cannot undo a native feature enabled
elsewhere in the selected dependency graph. Library crates should request only
the features they use; executables select their executor. Tokio synchronization
primitives remain a dependency of portable handles, but native scheduling
(Tokio `rt`/`time`, behind `structfs-service`'s `runtime` feature) is not.

The published 0.4.0 line, where handles were still a separate crate (merged
into `structfs-service` in 0.5), used:

```toml
[dependencies]
structfs-handles = { version = "0.4.0", default-features = false }
structfs-http = { version = "0.4.0", default-features = false }

[target.'cfg(not(target_arch = "wasm32"))'.dependencies]
# 0.4 only: structfs-handles also offered features = ["sync-bridge"] here.
structfs-http = { version = "0.4.0", features = ["blocking"] }
```

Independent consumer checks (also run against extracted Cargo archives):

```sh
cargo check --manifest-path tests/portable/Cargo.toml --locked --offline --target wasm32-unknown-unknown
cargo check --manifest-path tests/portable/Cargo.toml --locked --offline --features native
```

The browser host's own runtime tests remain in `featherweight/host/browser` and
run separately in CI. They establish behavior beyond Rust target compilation.
