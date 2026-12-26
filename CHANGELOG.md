# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/)
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `--single-core` on `build`, `check`, `run`, `test` and `clippy`: a
  one-core preset (`-j 1`, `-C codegen-units=1`, LTO off, incremental
  compilation off). On OpenTaskbar's 412-unit release build (opt-level `z`,
  thin LTO) the LLVM single-core cold build took ~877s vs ~210s on 16 cores
  (Cranelift single-core: ~401s). The preset only pays off when the machine
  really has one core, because Cargo's default parallelism already spreads
  codegen across cores; on multi-core machines `--single-core` trades
  throughput for a predictable, low-memory build.
- `--codegen-backend llvm|cranelift` on the same commands. `cranelift`
  requires a nightly toolchain with the `rustc-codegen-cranelift-<host>`
  component; other toolchains are rejected before the build starts. LTO is
  forced off (Cranelift does not support it) and the backend is part of the
  unit fingerprint so LLVM and Cranelift artifacts never mix. With
  `RUSTC=<nightly rustc>`, OpenTaskbar's cold release build dropped from
  ~210s to ~101s, the build reported no errors and produced both binaries
  (the app binary is ~1% larger: 137.8MB vs 136.7MB; its runtime behavior
  was not exercised). Feature coverage is Cranelift's, not
  OpenBuild's — LLVM remains the default and the safe choice for shipping
  builds.

### Changed

- Unit fingerprints are stored in a single indexed JSON map
  (`<profile>/.fingerprint/fingerprints.json`) instead of one file per unit;
  a warm build reads one file rather than 400+, and legacy per-unit files
  are adopted into the index once and then removed. OpenTaskbar no-op
  build ~75ms → ~65ms (wall ~140ms → ~125ms).
- Freshness checks reuse the file stamps collected while refreshing source
  listings instead of statting workspace inputs a second time.
  OpenTaskbar no-op scheduler phase ~83ms → ~72ms.
- Warm-build freshness verification no longer stats each artifact: directory
  listings are cached lazily so all artifacts in `target/<profile>/deps` are
  checked with one read, and artifacts/inputs under immutable Git checkouts
  reuse the same revision-identity shortcut as the registry source pool.
  OpenTaskbar no-op scheduler phase ~100ms → ~83ms.
- Git-backed package manifests are parsed once per checkout and cached as a
  `bincode` index (`~/.openbuild/cache/git-manifests/<checkout>.bin`), and
  registry source-pool existence checks read the pool directory once instead
  of per package. OpenTaskbar `plan.load_packages` ~54ms → ~9ms.
- Fingerprint freshness skips per-file stats for inputs that live inside
  the immutable registry source pool (`~/.openbuild/src/<checksum>/…`):
  the archive checksum already pins their identity, so only workspace
  files, build outputs and `OUT_DIR` reads are re-verified. OpenTaskbar
  no-op scheduler phase ~230ms → ~100ms (total ~240ms → ~105ms).
- Registry manifest cache is now a single indexed blob
  (`~/.openbuild/cache/manifests/manifests.blob` + `.idx`) decoded with
  `bincode`, so a build opens one file instead of 400+ JSON files and
  decodes only the packages it uses; legacy `<checksum>.json` entries are
  still honored. Lockfile lookups are indexed once instead of scanning
  the full package list per registry package. OpenTaskbar
  `plan.load_packages` ~80ms → ~55ms.
- Source-tree hashing for CAS keys goes through a persisted per-package
  source listing (`source-lists.json` beside the fingerprints): unchanged
  trees are verified with directory/file stamps only — no recursion and no
  content re-reads — while changed files are re-hashed individually
  (aggregate identity bumped to `openbuild-source-v2`). The in-memory hash
  cache now also validates its memo against the current file stamp, fixing
  stale hashes for files modified mid-build. OpenTaskbar no-op: CAS
  source-id phase ~80ms → ~30ms, total ~290ms → ~245ms.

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
- A package needed by both the target graph and the build graph now compiles
  once per graph, like Cargo: the build-graph unit uses the `build-override`
  profile (which clears `lto`, so its rlib carries no bitcode) while target
  dependents link the regular-profile unit. Previously a single
  build-override unit was shared, so LTO binaries could hit the
  "Can't find section .llvmbc" error, and dependency packages' `[[bin]]`
  targets were compiled even though Cargo builds only workspace members'
  binaries.
- `openbuild test --doc` runs library doctests through `rustdoc --test`.
- `openbuild clippy` lints workspace members through `clippy-driver`
  (dependencies compile with plain rustc, like Cargo clippy) and
  `openbuild fmt [--check]` formats member sources with `rustfmt`.
- `openbuild check --message-format=json` prints Cargo-compatible
  `compiler-message` JSON lines for rust-analyzer flycheck, keeping the
  summary line on standard error in JSON mode.
- Build profiles honor `[profile.<name>.package.<spec>]` overrides with
  Cargo's precedence: a named spec applies to any package (workspace members
  included), `package."*"` to non-member dependencies only, then
  `build-override` for build scripts, proc-macros and their dependencies.
  Workspace manifests such as OpenTaskbar's `codegen-units = 16` override for
  the app crate now take effect.
- `OPENBUILD_TRACE=1` prints per-unit scheduler start/end lines and phase
  timings for diagnosing parallelism.
- LTO builds now mirror Cargo's rustc flags: library rlibs compile with
  `-C linker-plugin-lto` (emitting bitcode for the final link instead of
  also running machine-code generation), final binaries and test harnesses
  get `-C lto=<value>`, and proc-macros and build scripts never take the
  LTO flag. Each running unit also holds a jobserver token so nested codegen
  threads and build-script C compilers share the same job budget as Cargo.
- Target auto-discovery follows Cargo: an explicit `[lib]` replaces the
  discovered library, and an explicit target suppresses the discovered
  target of the same kind at the same source path. A manifest such as
  OpenTaskbar's `[[bin]] name = "OpenTaskBar" path = "src/main.rs"` no
  longer compiles and links the app crate twice (the duplicate binary unit
  roughly doubled the release LTO tail).
- Scheduling uses a duration-weighted critical-path priority: each unit is
  ranked by its expected compile time (the last measured duration, kept in
  `durations.json` beside the fingerprints) plus the heaviest chain of
  dependents, falling back to a source-size estimate on cold builds. Heavy
  crates such as `windows` now start in the first wave instead of waiting
  behind alphabetically earlier small crates.
- Warm builds are faster to start: parsed registry manifests are cached
  under `~/.openbuild/cache/manifests/<checksum>.json` (keyed by the
  immutable `.crate` checksum), and `hash-cache.json` beside the
  fingerprints remembers file hashes tagged with length and mtime so
  unchanged sources are not re-read for the CAS source identity. A no-op
  release build of OpenTaskbar dropped from ~0.9 s to ~0.5 s, ahead of
  Cargo's ~0.6 s.
- `scripts/bench.py` is the Cargo-vs-OpenBuild benchmark kit: cold, warm
  no-op, warm single-file touch, and second-worktree scenarios with a
  markdown table and optional JSON report.

- `openbuild doc [--open]` builds HTML documentation for workspace
  libraries with `rustdoc` (dependencies compile first, then `--extern`
  artifacts from the deps directory link them).
- `openbuild vendor` copies every registry dependency source into
  `<workspace>/vendor/<name>-<version>`; the build engine prefers vendored
  sources (bypassing the checksum manifest cache) so vendored trees work
  offline and can be patched.
- `--target` accepts a custom target-spec JSON path (`.json` file) in
  addition to builtin triples: the platform (`cfg()` evaluation,
  target-specific deps) derives from the spec's `arch`/`vendor`/`os`/
  `env` fields. Cross-compilation remains unsupported, so specs must
  describe the host target.
- `openbuild doc --no-deps` documents against an already-built deps
  directory without compiling dependencies first.
- `OPENBUILD_PROCMACRO_ALLOW` gates proc-macro execution like the
  build-script allowlist: denied proc-macros fail the build before
  rustc can load them (network egress of allowed code is not filtered;
  that would require an OS sandbox).
- Build-script execution policy: `OPENBUILD_BUILDSCRIPT_ALLOW` can
  restrict which packages' build scripts run (`none` denies all, a
  comma-separated list allows only those packages, unset is Cargo's
  allow-all). Denied scripts compile but never execute; the build
  proceeds with an empty script output and a warning.
- `openbuild audit [--deny-license <SPDX>]... [--advisory-db <file.json>]`
  scans lockfile packages for denied license tokens, missing licenses
  and advisory-database matches (semver `affected` ranges); findings
  fail the command unless `--warn-only` is passed.
- Remote CAS blobs use a zstd cold tier: payloads (≥4 KiB) that shrink
  when compressed are stored behind an `OBZ1` magic prefix and
  decompressed transparently on fetch (digest-verified afterwards);
  raw payloads remain readable for backwards compatibility.
- Remote CAS for teams/CI: with `OPENBUILD_REMOTE_CAS=<url>`, stores
  mirror action entries and blobs to a remote over a tiny HTTP protocol
  (`GET`/`PUT /blobs/<hash>`, `/actions/<key>.json`) and fetch them back
  on local misses, verifying BLAKE3 digests and degrading silently when
  the remote is unreachable. `openbuild cas-serve [--root] [--bind]`
  hosts such a store; verified end-to-end (producer push, local CAS
  removed, consumer restore from the server alone).
- `openbuild test` replays successful results from
  `<target>/<profile>/.fingerprint/test-results.json`, keyed by the test
  binary's BLAKE3 digest plus filter and forwarded args; failures always
  re-run, and `--no-cache` disables replay. A repeat run over unchanged
  binaries reports them as `[cached]` without executing them.
- `openbuild bench [--release] [--cycles N] [--no-cold]` measures
  OpenBuild on the current workspace natively: one cold build into a
  throwaway target directory plus repeated warm prepare+build cycles
  (median/best). The Cargo head-to-head stays in `scripts/bench.py`.
- `openbuild self-update [--check]` updates openbuild from GitHub
  releases: picks the platform asset (skipping archives and checksum
  sidecars), verifies an optional `<asset>.sha256` companion, and swaps
  the binary beside itself. `OPENBUILD_UPDATE_REPO` overrides the
  `owner/repo` queried. Live-verified against the published v0.1.0
  GitHub release (`--check` reports up to date; the replace path is
  covered by mock-transport tests).
- CAS materialization now prefers copy-on-write reflinks on Unix
  (Linux `FICLONE`, macOS `clonefile`) before hardlink/copy, so cloned
  artifacts never share an inode with the blob; the FFI is the workspace's
  single deliberate `unsafe` boundary, allow-listed only in
  `openbuild-cas`. Linux cross-checks pass; macOS runtime verification is
  pending a Mac/CI runner.
- Official head-to-head on OpenTaskbar (`scripts/bench.py`, release,
  wrapper stripped): cold 210.0s vs Cargo 217.2s (1.03x), warm no-op
  0.42s vs 0.63s (1.48x), warm single-file touch 103.7s vs 109.6s (1.06x),
  second worktree 120.5s vs 200.9s (1.67x) — OpenBuild ahead in all four
  scenarios.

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
