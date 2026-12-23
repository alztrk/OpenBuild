# Roadmap

The detailed, long-form plan lives in
[openbuild_standalone_roadmap.md](openbuild_standalone_roadmap.md) at the
repository root. This file tracks the high-level phases and their exit gates.

| Phase | Scope | Exit gate |
| --- | --- | --- |
| 0 - Skeleton and contracts (current) | 10-crate workspace, shared dependency and lint policy, CI, fixtures, working `--help` / `--version` | `cargo test --workspace` green; crate graph fixed |
| 1 - Packages and resolution | `manifest`, `pkg`, `resolve` | `openbuild fetch` and `openbuild tree` on a real multi-package project without Cargo; Cargo-compatible `Cargo.lock` |
| 2 - Build engine | `toolchain`, `buildscript`, `engine` | build and run a real app with `build.rs` and a proc-macro, without Cargo |
| 3 - Global AC/CAS | `cas`, fail-open gates | zero rebuilds in a second worktree, byte-identical outputs |
| 4 - Real-world stress | Full pipeline on a large multi-crate workspace | `openbuild build --release` on the stress target |
| 5 - Daily driver (v1.0) | Full CLI surface, parallel test runner, GC, IDE integration | a full developer workflow served by `openbuild` alone |
| 6 - Cross-platform and team scale (v2.0) | Linux/macOS storage, remote CAS, benchmarks, docs, vendoring | Windows + Linux + macOS CI green; shared remote cache |

## Phase 0 checklist

- [x] Cargo workspace with ten crates and an acyclic dependency graph
- [x] Shared `[workspace.dependencies]` and `[workspace.lints]`
- [x] `rust-toolchain.toml`, `rustfmt.toml`, `.gitignore`, `.gitattributes`
- [x] Dual MIT / Apache-2.0 licensing, README, ARCHITECTURE, CHANGELOG, `deny.toml`
- [x] CI for Windows and Linux (fmt, clippy, test)
- [x] Working `openbuild --help` and `openbuild --version`
- [x] Fixture projects: `minimal-bin`, `mini-workspace`, `build-script-demo`
