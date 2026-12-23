# OpenBuild

A standalone, Cargo-compatible Rust build system and package manager.

OpenBuild builds and manages Rust projects using only `rustc` and the
platform linker: no Cargo installation is required. It aims for full
compatibility with `Cargo.toml`, `Cargo.lock`, the `CARGO_*` build-script
environment and the `cargo::` directive protocol, while sharing a
machine-wide content-addressed cache across projects and Git worktrees.

> Phase 2 & 3: `openbuild` currently implements `tree`, `fetch`, `build`,
> `check`, `run`, `clean`, and `gc`, including parallel DAG scheduling,
> `rustc` `.rmeta` pipelining, fingerprint-based skipping, fast linker
> auto-discovery (`lld-link` / `rust-lld` / `mold` / `ld.lld`), `build.rs`
> execution (`links` / `DEP_*`), proc-macros, a lockless source pool, and a
> global BLAKE3 AC/CAS shared across projects and worktrees.

## Workspace layout

| Crate | Responsibility |
| --- | --- |
| `openbuild-manifest` | `Cargo.toml` / `Cargo.lock` (v3/v4) parsing, workspace inheritance, configuration |
| `openbuild-pkg` | crates.io sparse index, parallel `.crate` downloads, Git sources, vendoring |
| `openbuild-resolve` | PubGrub resolver, MSRV-aware resolution, feature unification, `cfg()` evaluation |
| `openbuild-toolchain` | `rustc`, rustup, MSVC SDK and linker discovery and fingerprinting |
| `openbuild-buildscript` | `build.rs` compilation and execution, `CARGO_*` environment, `cargo::` protocol |
| `openbuild-cas` | Global BLAKE3 action cache + content store, hardlink/CoW, fail-open gates, GC |
| `openbuild-engine` | Critical-path DAG scheduler, `rustc` pipelining, proc-macros, linking |
| `openbuild-test` | Parallel test runner, doctests, test-result caching |
| `openbuild-ide` | `rust-project.json` generation, machine-readable metadata, flycheck support |
| `openbuild-cli` | The single static `openbuild` binary |

## Development

The pinned toolchain is declared in `rust-toolchain.toml`. The fixture
projects under `tests/fixtures/` are standalone Cargo projects used as test
data and are excluded from the workspace.

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run -p openbuild-cli -- --help
```

See [ARCHITECTURE.md](ARCHITECTURE.md) for the crate graph and
[ROADMAP.md](ROADMAP.md) for the phased plan.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
