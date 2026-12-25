# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/)
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed

- Registry resolution now supports duplicate versions of one crate, like
  Cargo: solver package ids encode the semver compatibility class of each
  requirement, so incompatible classes (`windows-sys` `^0.61` and `^0.101`,
  or `core` `^1` and `^2`) resolve side by side while compatible ones stay
  unified on a single version. Lockfile entries pin the right class per
  dependent.

### Added

- Phase 0 workspace skeleton: ten crates with an acyclic layered dependency
  graph, shared workspace dependencies and lints.
- Toolchain pinning, formatting configuration and repository text
  normalization.
- Dual MIT / Apache-2.0 licensing, README, architecture and roadmap documents.
- `cargo-deny` policy and GitHub Actions CI for Windows and Linux.
- Fixture projects for a dependency-free binary, a workspace with a path
  dependency and a build script that sets a `cfg` flag.
- `openbuild` CLI with working `--help` and `--version`.
- Phase 1A: `Cargo.toml` (editions 2015-2024, resolver 1/2/3, workspace
  inheritance, target-specific dependencies, auto-discovered targets) and
  native `openbuild.toml` parsing, `Cargo.lock` v3/v4 and `openbuild.lock`
  reading/writing, `cfg()`-aware feature unification and the `openbuild tree`
  command (`--manifest-path`, `--target`, `-d`, `-i`, `-e features`).
- Phase 1B & 2: lockless sparse index (`tame-index` with pooled `ureq::Agent`),
  PubGrub resolver with platform-independent lockfiles, parallel `.crate`
  downloads, immutable SHA-256 source pool, `gix` Git checkout support,
  `rustc` toolchain discovery (single `--print sysroot --print cfg` query and
  rustup proxy bypass), `build.rs` execution (`cargo:` / `cargo::` directives,
  transitive `rustc-link-lib` / `rustc-link-search`, `rerun-if-changed` /
  `rerun-if-env-changed` caching), proc-macros, deterministic
  `-C extra-filename` hashing, parallel critical-path DAG scheduling with
  `jobserver` and `.rmeta` pipelining, fingerprint-based up-to-date skipping,
  warning propagation on successful builds, profile overrides with
  `build-override` defaults, incremental builds for local debug units,
  `--cap-lints allow` for registry dependencies, and `-j` / `--jobs` on
  `build`, `check`, and `run`.
- Phase 3 & follow-up optimizations: global BLAKE3 action cache and
  content-addressed blob store (`openbuild-cas`) with atomic writes,
  hardlink/copy materialization, `--remap-path-prefix` cross-project registry
  artifact reuse, fail-open gates, parallel sparse index prefetching during
  PubGrub resolution, `package.links` / `DEP_<LINKS>_<KEY>` build script
  metadata propagation, per-build hash memoization, zero-clone scoped worker
  borrows, and adjacency-based ready-queue scheduling.
- Fast linker auto-discovery (`lld-link` / bundled `rust-lld` on Windows MSVC,
  `mold` / `ld.lld` on Linux) respecting explicit `RUSTFLAGS` linker overrides,
  and global AC/CAS garbage collection (`Cas::gc` and `openbuild gc
  --max-size --max-age --dry-run`).
- Phase 5 daily-driver CLI: `openbuild init` (new project scaffolding),
- package management: `openbuild new` (scaffold a new package directory),
  `openbuild add` (add registry dependencies to any manifest section with
  `@`-requirements, features, `--dev` / `--build` / `--target` tables, picking
  the latest compatible version and refreshing the lockfile),
  `openbuild remove` (format-preserving removal across normal/dev/build and
  `target.*` tables with lockfile refresh) and `openbuild update` (re-resolve
  the whole lockfile, or bump only the named registry packages in place).
  `openbuild timings` (prepare/plan/build phase report), `openbuild doctor`
  (workspace, toolchain, resolution and CAS diagnostics) and
  `openbuild test` — a parallel, process-isolated test runner (nextest model)
  covering lib/bin unit tests and `tests/*.rs` integration tests, with name
  filters, `--no-run`, `-j` jobs and fingerprint/CAS-cached test binaries.
