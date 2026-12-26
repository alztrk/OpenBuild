# OpenBuild cold-build analysis: build scripts and the `windows` critical path

Prepared for an external reviewer/agent. Repo: <https://github.com/alztrk/OpenBuild>
(commit `33c18d4`, December 2026). Everything below is from a single traced run
unless noted; treat the numbers as indicative rather than statistically robust.

## 1. Context

OpenBuild is a standalone Cargo-compatible Rust build system (no Cargo
dependency). It parses `Cargo.toml`, resolves and fetches dependencies into a
content-addressed source pool (`~/.openbuild/src/<sha256>/…`), builds a unit
DAG, and drives `rustc`/linkers directly with a parallel scheduler, a `.rmeta`
pipelining step, fingerprints for skipping, and a shared BLAKE3 action cache.
Build scripts (`build.rs`) are a supported unit type with Cargo-compatible
environment and `cargo::` output directives.

The question this report answers: **on a cold release build of a real
workspace, what happens with build scripts, and what dominates the time?**

## 2. How build scripts work in OpenBuild

1. **They are ordinary units.** Each package with a `build.rs` gets a
   `CrateType::BuildScript` unit, compiled to
   `target/<profile>/build/<pkg>-<version>/build-script-build.exe`. Its own
   dependencies (build-dependencies plus host-graph crates) build first. Build
   scripts always use the build-override profile (opt-level 0, no debuginfo),
   even in release builds.
2. **They gate their package.** The package's lib/bin unit has a
   `build_script_dep` edge and is not scheduled until the script unit is
   completely `Done` (compiled *and* executed). A unit that declares
   `links = "..."` also gates its direct dependents through
   `linked_script_deps`.
3. **Running them.** The script is spawned with `OUT_DIR`, `CARGO_MANIFEST_DIR`,
   `CARGO_PKG_*`, `PROFILE`, `OPT_LEVEL`, `DEBUG`, `RUSTC`, `RUSTDOC`,
   `TARGET`/`HOST`, `NUM_JOBS`, `CARGO_ENCODED_RUSTFLAGS`, `CARGO_FEATURE_*`,
   and `DEP_<LINKS>_<KEY>` metadata from linked dependencies. It inherits the
   jobserver tokens so compilers it spawns (the `cc` crate, etc.) respect `-j`.
4. **Output.** stdout lines starting with `cargo:` / `cargo::` are parsed into
   a `BuildScriptOutput` (`rustc-cfg`, `check-cfg`, `rustc-env`,
   `rustc-link-lib`, `rustc-link-search`, `rerun-if-changed`,
   `rerun-if-env-changed`, warnings, metadata). The output is hashed
   (`script_output_hash`) and folded into the config hash of every dependent,
   so changed output invalidates dependents' fingerprints; it is persisted in
   the unit fingerprint so a warm build reuses it without re-running anything.
5. **Warm/re-run behavior.** Fresh fingerprint → script is neither compiled nor
   run. If only a watched path/env changed, a `run_script_only` path skips
   recompiling the executable and just re-runs it to regenerate `OUT_DIR`.

## 3. Environment and method

- Workspace: OpenTaskbar (`D:\projects\OpenTaskbar-worktrees\bench-01`), 10
  workspace members, **412 units** in total, **40 build-script units**.
- Profiles: `[profile.release]` has `opt-level = "z"`, `lto = "thin"`,
  `codegen-units = 1`, `strip = "symbols"`, `incremental = false`;
  `opentaskbar-app` overrides `codegen-units = 16`.
- Machine: Windows x64, 16 logical cores.
- Command (cold, empty target dir and empty action cache, warm `src/` pool):

  ```sh
  RUSTC=<nightly rustc with rustc-codegen-cranelift component> \
  OPENBUILD_TRACE=1 \
  openbuild build --release --codegen-backend cranelift --target-dir target-trace
  ```

- `OPENBUILD_TRACE=1` prints `[trace]` phase timings and one
  `TRACE start/end <index> <crate> <ms>` line per unit (ms since scheduler
  start). No per-unit instrumentation was added; the data below is parsed from
  those lines plus mtimes of files in `target-trace/release/build/`.

Reference points for the same workspace on the same machine:

| Build | Time |
| --- | --- |
| Cargo, release, cold, 16 cores (LLVM) | 217.2s |
| OpenBuild, release, cold, 16 cores (LLVM) | 210.0s |
| OpenBuild, release, cold, 16 cores, **Cranelift** | **104.4s** |
| OpenBuild, release, cold, `--single-core` (1 job) + Cranelift | 401.0s |
| OpenBuild, release, cold, `--single-core` (1 job) + LLVM | 877.0s |

## 4. Results from the traced cold build (104.4s wall)

Phase timings (from `OPENBUILD_TRACE`):

```
plan.load_packages    408 ms
plan.features+order   416 ms
plan.graphs           420 ms
um.weights            123 ms
um.metas              161 ms
build_unit_metas      288 ms
scheduler           103.94 s
build: 412 units (412 compiled, 0 cached) in 103.95s
```

So planning/metadata is ~1.7s of the wall; **the scheduler phase is 99.5% of the
build**.

### 4.1 Build-script cost

| Metric | Value |
| --- | --- |
| Build-script units | 40 (of 412) |
| Sum of build-script compile durations | 43.5 thread-seconds (≈ 6% of all unit time) |
| Longest script compile | 3.62s |
| Longest script *execution* (compile end → last file in `out/`) | 2.49s (`opentaskbar-core` locale catalog generation) |
| Last build script finishes (compile + run) | at 35.1s into the 104s build |
| Scripts with non-empty `out/` | 15 |

Build scripts are compiled mostly in the first ~35s, largely in parallel with
other work, and are **not** the dominant cost. Some individual scripts are
noticeably expensive though: `opentaskbar-core`'s `build.rs` (677 lines,
generates compressed locale catalogs) runs 2.49s after compiling, and
`opentaskbar-app`'s script runs the MSVC resource compiler (`rc`) via
`embed-resource` (0.73s after compile in this run).

### 4.2 The problem: concurrency collapse and a single 60s unit

Concurrency (units in flight, from the TRACE lines):

| Window | Avg concurrency | Peak |
| --- | --- | --- |
| 0–10s | 15.0 | 16 |
| 10–20s | 15.5 | 16 |
| 20–30s | 15.5 | 16 |
| 30–40s | 14.5 | 16 |
| 40–50s | **1.0** | 1 |
| 60–70s | 3.2 | 4 |
| 70–80s | 4.7 | 7 |
| 80–90s | 2.5 | 4 |
| 90–100s | 1.5 | 2 |
| 100–104s | 0.3 | 1 |

Half of all units finish by 19.5s, 90% by 32.8s, but the build runs to 104s.
The cause is the critical path, and specifically one crate:

| Unit | Start | End | Duration |
| --- | --- | --- | --- |
| `windows` (0.61.3 or 0.62.2 — exact version not pinned down; the matching `libwindows-<hash>.rlib` is 153.9 MB) | 12.9s | 72.4s | **59.5s** |
| `plainui` | 73.6s | 87.9s | 14.3s |
| `opentaskbar_platform` | 65.2s | 80.2s | 14.9s |
| `gpui` | 64.3s | 80.4s | 16.1s |
| `opentaskbar_ui` | 78.4s | 84.8s | 6.4s |
| `opentaskbar_widgets_ui` | 82.1s | 89.6s | 7.5s |
| `opentaskbar_settings` | 86.5s | 96.4s | 9.8s |
| `opentaskbar_app` | 92.0s | 101.6s | 9.6s |
| final link `OpenTaskBar.exe` | 101.6s | 103.9s | 2.3s |

`windows` starts at 12.9s (once its own dependencies' metadata is ready), runs
for 59.5s on one core, and nothing that depends on it can start until it ends
at 72.4s. Ten units start after that point, and they form a nearly serial
chain (`plainui`/`gpui`/`platform` → `ui` → `widgets_ui` → `settings` →
`app` → link) with only 1–5 units overlapping.

Other long units (all feeding that tail or competing for the 16 slots early):

| Unit | Duration |
| --- | --- |
| `windows_sys` (two variants) | 18.9s, 17.9s |
| `gpui` | 16.1s |
| `opentaskbar_platform` | 14.9s |
| `read_fonts` | 14.8s |
| `plainui` | 14.3s |
| `opentaskbar_core` | 10.5s |
| `image` | 10.4s |
| `opentaskbar_settings` | 9.8s |
| `opentaskbar_app` | 9.6s |
| `moxcms` | 8.4s |
| `zerocopy` | 7.8s |
| `opentaskbar_widgets` | 7.7s |
| `opentaskbar_widgets_ui` | 7.5s |
| `syn` (two variants) | 6.6s, 6.6s |

Sum of all unit durations is 698.7 thread-seconds over 103.9s makespan
(≈ 6.7 average concurrency overall; the theoretical lower bound on 16 cores
is ~44s if perfectly packed).

## 5. Why this matters / what we think the issue is

The scheduler already uses a critical-path priority (bottom-level weights from
previous build durations, persisted in `durations.json`, plus a bonus for
build scripts and proc-macros). Despite that, the cold build wastes most of
the machine after ~40s because **a single crate (`windows`) is on the critical
path and takes 60s on one core, while the scheduler has no way to shorten it**:

- It cannot split a crate's codegen across units unless the manifest/profile
  asks for it. `windows` has `codegen-units = 1` inherited from
  `[profile.release]` (the app crate overrides to 16, the facade crate does
  not). With Cranelift, cgu=1 means one thread for a 60s compile.
- More generally, per-crate parallelism (codegen units) vs. cross-crate
  parallelism is a trade-off the profile currently controls globally; only one
  package overrides it.
- `--codegen-backend cranelift` is already a ~2x cold win over LLVM
  (104s vs 210s), but the remaining 60s `windows` unit and the serial tail
  dominate the post-40s phase.

## 6. Open questions for the reviewer

1. Is there a scheduling policy that would improve the 40s–104s tail without
   sacrificing the saturated first 40s? E.g. starting `plainui`/`gpui` earlier
   (they only need `windows`'s metadata, and the scheduler already has a
   `.rmeta` pipelining path — is `windows`'s `.rmeta` emitted early enough, or
   does the `windows` facade emit metadata only at the end of its 60s
   compile?).
2. Should OpenBuild override `codegen-units > 1` for very large crates on
   cold builds (like Cargo's jobserver guidance), or expose a per-crate
   `codegen-units` heuristic without touching user manifests?
3. Is the build-script execution model (run after full compile, gate the
   package) ever on the critical path in this workspace? Our data says the last
   script ends at 35s, so no — but if a script had long execution the
   `run_script_only` / pipeline behavior might matter.
4. Anything in the Cranelift flag set (LTO is forced off, cgu from profile)
   that would speed up the `windows` compile further?

## 7. Reproduction

```sh
# openbuild binary: git checkout 33c18d4, cargo build --release -p openbuild-cli
# nightly rustc with rustc-codegen-cranelift-<host> component installed
cd <OpenTaskbar checkout>
rm -rf target-trace
OPENBUILD_TRACE=1 RUSTC=<nightly>/bin/rustc.exe \
  openbuild build --release --codegen-backend cranelift --target-dir target-trace \
  > trace.log 2>&1
```

`trace.log` contains `[trace]` phase lines and `TRACE start/end <idx> <crate>
<ms>` events; unit durations are `end - start`. Build-script run times were
estimated from file mtimes under `target-trace/release/build/*/{build-script-build.exe,out/*}`.

### Relevant code

- `crates/openbuild-buildscript/src/lib.rs` — `BuildScriptOutput` and
  `parse_output` (directive parser).
- `crates/openbuild-engine/src/lib.rs` — `BuildPlan::run_build_script`
  (environment setup and execution).
- `crates/openbuild-engine/src/scheduler.rs` — unit graph edges
  (`build_script_dep`, `linked_script_deps`), `is_ready`, `run_unit_job`
  (invokes the script), `run_script_only` fast path, priority/weights
  (`build_unit_metas`).
- `crates/openbuild-engine/src/fingerprint.rs` — `is_fresh`,
  `snapshot_build_script_watches`, `script_output_hash`.
- `crates/openbuild-engine/src/profile.rs` — `ProfileSettings`
  (opt/debuginfo/cgu/LTO/incremental/codegen-backend), build-override defaults.
