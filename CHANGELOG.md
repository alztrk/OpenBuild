# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/)
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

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
