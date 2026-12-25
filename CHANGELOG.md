# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/)
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed

- Local crates are now compiled from their package root with a relative
  crate root (`src/lib.rs`), like Cargo. Compiler diagnostics and panic
  locations show the real `src/lib.rs` instead of a
  `/openbuild/src/<crate>-<hash>/...` remapped path; the artifact still
  embeds the relative path, so it stays path-independent for
  cross-worktree CAS reuse, and compiler-wrapper cache keys (sccache) no
  longer depend on the directory `openbuild` was invoked from. The
  dependency scanner resolves the relative dep-info entries against the
  package root.
- Registry resolution now supports duplicate versions of one crate, like
  Cargo: solver package ids encode the semver compatibility class of each
  requirement, so incompatible classes (`windows-sys` `^0.61` and `^0.101`,
  or `core` `^1` and `^2`) resolve side by side while compatible ones stay
  unified on a single version. Lockfile entries pin the right class per
  dependent.
- rustc invocations now pass `--edition=<year>` in joined form so wrapper
  caches like `sccache` treat library compilations as cacheable; the previous
  space-separated form leaked the edition year into the wrapper's input-file
  count and marked every invocation non-cacheable, forcing a full recompile on
  every build.
- Feature activation now expands `dep:` optional dependencies, honors weak
  (`dep?/feature`) and implicit optional-dependency features, and no longer
  leaks dev-dependency features into the shared target-context feature set;
  activation iterates to a fixpoint so weak entries catch up with strong
  activations processed later.
- The build plan now drops packages that never compile on the current platform
  (unix-only helpers, wasm shims, ...) by computing reachability from the
  workspace roots through the same target- and feature-filtered edges the units
  use, mirroring Cargo's unit graph (tokio-full stress: 22 -> 16 units).
- LTO units embed LLVM bitcode (`-C embed-bitcode=yes`) so the final link can
  consume it, and CAS action keys are bumped to v3 to invalidate pre-bitcode
  entries.
- Build scripts now receive the full `CARGO_PKG_*` metadata (authors,
  description, homepage, license, repository, version pre-release),
  `CARGO_FEATURE_*` flags, `RUSTDOC` and `CARGO_ENCODED_RUSTFLAGS`, matching
  Cargo.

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
- Shared `[workspace.package]` metadata (authors, description, homepage,
  repository, documentation) inherited by member packages, and a
  `Toolchain::rustdoc()` accessor resolving `rustdoc` next to `rustc`.

### Changed

- Toolchain discovery now caches its result on disk under
  `~/.openbuild/toolchain`, keyed by everything that selects the toolchain:
  the `rustc` binary's path and modification stamps, `RUSTUP_TOOLCHAIN`, the
  rustup default-toolchain setting, and any `rust-toolchain.toml` up the
  directory tree. A cached entry is only trusted when the resolved `rustc`
  still matches the stamps recorded with it, so in-place toolchain updates
  invalidate it. This removes the two `rustc` spawns from every warm build,
  cutting a no-op `openbuild build` on an 18-crate tree from ~85ms to ~74ms
  in-process — now faster than Cargo's ~105ms no-op build.
- Toolchain discovery now queries `rustc -vV` and `rustc --print sysroot
  --print cfg` concurrently (`std::thread::scope`) instead of sequentially.
  The two spawns dominated the prepare phase of warm builds; running them in
  parallel halves discovery's wall time and cuts a no-op `openbuild build`
  on an 18-crate tree from ~117ms to ~85ms in-process, closing most of the
  remaining gap with Cargo's ~117ms no-op build.
