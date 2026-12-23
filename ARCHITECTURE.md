# Architecture

OpenBuild is a Cargo-compatible Rust build system and package manager that
runs on top of `rustc` and the platform linker alone. The code is organized as
a Cargo workspace of small, single-purpose crates with a strictly layered,
acyclic dependency graph.

## Layer contract

| Layer | Crates | May depend on |
| --- | --- | --- |
| 0 - Foundations | `openbuild-manifest`, `openbuild-toolchain`, `openbuild-cas` | nothing |
| 1 - Packages | `openbuild-pkg` | layer 0 |
| 2 - Resolution | `openbuild-resolve` | layers 0-1 |
| 3 - Build scripts | `openbuild-buildscript` | layers 0-2 |
| 4 - Engine | `openbuild-engine` | layers 0-3 |
| 5 - Integrations | `openbuild-test`, `openbuild-ide` | layers 0-4 |
| 6 - Frontend | `openbuild-cli` | any layer below |

Rules:

1. A crate may only depend on crates in lower layers; upward edges, or
   sideways edges between crates of the same layer, are forbidden.
2. The layer-0 crates never depend on another `openbuild-*` crate.
3. `openbuild-engine` is the composition point: it owns the unit graph and
   orchestrates every lower layer. Integration crates (`test`, `ide`) consume
   the engine, and the CLI is the only crate allowed to wire everything
   together.

## Workspace conventions

- Edition 2024, `resolver = "3"`, MSRV declared in `[workspace.package]`.
- Shared dependency versions live in `[workspace.dependencies]`; members
  inherit them with `dep.workspace = true`.
- Shared lints live in `[workspace.lints]`; every member inherits them with
  `[lints] workspace = true`. CI builds with `-D warnings`.
- `tests/fixtures/` contains standalone Cargo projects (each with its own
  `[workspace]` table) used as test data; they are excluded from the
  workspace.

## Verification

CI runs on Windows and Linux:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```
