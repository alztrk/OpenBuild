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

## Phase 4 checklist (real-world stress: OpenTaskbar)

- [x] `openbuild build --release` builds OpenTaskbar (10 members, git deps,
      `windows`, `gpui`, C sources) without Cargo
- [x] Second worktree and warm builds measured head-to-head against Cargo
      (`scripts/bench.py`): cold 1.03x, warm-noop 1.48x, warm-touch 1.06x,
      second worktree 1.67x (release, wrapper stripped)

## Phase 5 checklist (daily driver, v1.0)

- [x] `openbuild init` (project scaffolding)
- [x] `openbuild new`, `add`, `remove`, `update` package-management commands
- [x] `openbuild timings` (prepare / plan / build phase report)
- [x] `openbuild doctor` (workspace, toolchain, resolution, CAS diagnostics)
- [x] Parallel test runner (`openbuild test`: unit + integration tests,
      filters, `--no-run`, `-j`, cached test binaries)
- [x] Doctests (`rustdoc --test`, `openbuild test --doc`)
- [x] `openbuild clippy` / `openbuild fmt` integration
- [x] rust-analyzer flycheck (`check --message-format=json`)
- [x] Global AC/CAS garbage collection (`openbuild gc`)
- [x] IDE integration (`openbuild ide rust-project`)

## Phase 6 checklist (cross-platform and team scale, v2.0)

Current focus is Windows-only: the items below marked deferred are
parked until the Windows side is fully settled.

- [x] `openbuild doc` (`--open`) via `rustdoc`
- [x] `openbuild vendor` (vendored sources preferred by the engine)
- [x] Benchmark kit (`scripts/bench.py`) and OpenTaskbar head-to-head numbers
- [ ] Linux/macOS storage: reflink implemented (`FICLONE` / `clonefile`
      before hardlink/copy, Linux cross-check green) — **deferred**
      (Windows-first focus; macOS CI runner removed until revisited)
- [x] `openbuild self-update` (`--check`, platform asset pick, optional
      sha256 verification, binary swap; live-verified against the
      published v0.1.0 GitHub release)
- [x] `openbuild bench` command (cold into throwaway target dir + warm cycles)
- [x] Optional remote HTTP CAS for team/CI sharing
      (`OPENBUILD_REMOTE_CAS`, `openbuild cas-serve`; S3/zstd cold tier pending)
- [x] zstd-compressed cold CAS tier (remote blobs compress behind an
      `OBZ1` magic prefix; raw payloads still readable)
- [x] Content-based test-result caching (`openbuild test`, `--no-cache` to bypass)
- [x] License/advisory audit hook (`openbuild audit`)
- [x] Build-script sandboxing (opt-in `OPENBUILD_BUILDSCRIPT_ALLOW` allowlist)
- [x] Custom JSON target spec (`--target <file>.json`, host specs)
- [x] `openbuild doc --no-deps`
- [x] Proc-macro allowlist (`OPENBUILD_PROCMACRO_ALLOW`; network egress remains unfiltered by design)
