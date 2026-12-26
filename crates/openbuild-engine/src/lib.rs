//! Build engine for OpenBuild.
//!
//! The engine owns the unit graph and orchestrates every lower layer: it
//! loads package sources (local directories and the content-addressed pool),
//! builds a [`BuildPlan`], then drives `rustc` in parallel with pipelining,
//! fingerprint skipping, `build.rs` execution and `jobserver` coordination.
//! It depends on every crate below it and must never be depended on by them.

mod buildscript_policy;
mod fingerprint;
mod manifest_cache;
mod profile;
mod scheduler;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use openbuild_buildscript::{BuildScriptOutput, parse_output};
use openbuild_manifest::{
    DependencyKind, DependencySource, Edition, Package, Profile as ManifestProfile, TargetKind,
    Workspace,
};
use openbuild_pkg::{PkgConfig, SourcePool, sha256_hex};
use openbuild_resolve::{PackageKey, Platform, Resolution, ResolveError, workspace_packages};
use openbuild_toolchain::{Toolchain, ToolchainError};
use thiserror::Error;

/// Suffix of executable files on the current platform.
pub const EXE_SUFFIX: &str = if cfg!(windows) { ".exe" } else { "" };

/// Errors produced while planning or executing a build.
#[derive(Debug, Error)]
pub enum BuildError {
    /// Loading the workspace or a manifest failed.
    #[error(transparent)]
    Manifest(#[from] openbuild_manifest::ManifestError),
    /// Resolving the workspace failed.
    #[error(transparent)]
    Resolve(#[from] ResolveError),
    /// Discovering the toolchain failed.
    #[error(transparent)]
    Toolchain(#[from] ToolchainError),
    /// A package source failed.
    #[error(transparent)]
    Package(#[from] openbuild_pkg::PkgError),
    /// A package in the resolution has no local sources.
    #[error(
        "package `{package}` cannot be built: Git packages are not supported by the build engine yet"
    )]
    UnsupportedSource {
        /// Package that cannot be built.
        package: String,
    },
    /// A locked package's sources are not in the local pool.
    #[error("`{package}` is not available in `{pool}`; run `openbuild fetch` first")]
    MissingSource {
        /// Package that is missing.
        package: String,
        /// Pool that was searched.
        pool: PathBuf,
    },
    /// A proc-macro crate is denied by the execution policy.
    #[error(
        "proc-macro from package `{package}` is denied by policy ({env}); add it to the allowlist to build"
    )]
    ProcMacroDenied {
        /// Package providing the proc-macro.
        package: String,
        /// Environment variable carrying the allowlist.
        env: &'static str,
    },
    /// A lockfile entry has no checksum.
    #[error("`{package}` has no checksum in the lockfile; regenerate it with `openbuild fetch`")]
    MissingChecksum {
        /// Package that is missing a checksum.
        package: String,
    },
    /// A dependency declaration has no matching resolved package.
    #[error("dependency `{dependency}` of `{package}` was not resolved")]
    UnresolvedDependency {
        /// Package that declares the dependency.
        package: String,
        /// Dependency name as declared.
        dependency: String,
    },
    /// The local package graph contains a cycle.
    #[error("cyclic local package graph at `{package}`")]
    Cycle {
        /// Package where the cycle was detected.
        package: String,
    },
    /// A filesystem operation failed.
    #[error("failed to access `{path}`: {source}")]
    Io {
        /// Path that failed.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
    /// A compiler invocation could not be started.
    #[error("failed to run `{command}`: {source}")]
    Spawn {
        /// Command that was attempted.
        command: String,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
    /// A unit failed to compile.
    #[error("failed to compile `{crate_name}`:\n{stderr}")]
    Compile {
        /// Crate that failed.
        crate_name: String,
        /// Compiler diagnostics.
        stderr: String,
    },
    /// `rustc` succeeded but no library artifact was produced.
    #[error("`rustc` produced no library artifact for `{crate_name}`")]
    MissingArtifact {
        /// Crate that was compiled.
        crate_name: String,
    },
    /// The requested codegen backend is not available for this toolchain.
    #[error("codegen backend `{backend}` is not available: {reason}")]
    UnsupportedCodegenBackend {
        /// Backend that was requested.
        backend: String,
        /// Why the toolchain cannot load it.
        reason: String,
    },
    /// A build script exited unsuccessfully.
    #[error("build script of `{package}` failed:\n{stderr}")]
    BuildScript {
        /// Package whose build script failed.
        package: String,
        /// Captured diagnostics.
        stderr: String,
    },
    /// A produced executable could not be run.
    #[error("failed to run `{path}`: {source}")]
    Execute {
        /// Executable that was attempted.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
    /// A produced executable exited unsuccessfully.
    #[error("`{path}` exited with {status}")]
    RunFailed {
        /// Executable that ran.
        path: PathBuf,
        /// Exit status description.
        status: String,
    },
}

/// Build profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// Unoptimized build with debug information.
    Debug,
    /// Optimized build.
    Release,
}

impl Profile {
    /// Directory under `target/` holding this profile's artifacts.
    #[must_use]
    pub fn directory(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Release => "release",
        }
    }
}

/// Whether units are fully built or only type-checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BuildMode {
    /// Produce real artifacts.
    Build,
    /// Produce metadata only.
    Check,
}

/// Kind of artifact a unit produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrateType {
    /// A Rust library, linked by dependents.
    Lib,
    /// A procedural-macro library, loaded by the compiler.
    ProcMacro,
    /// An executable binary.
    Bin,
    /// A compiled `build.rs` that runs before its package.
    BuildScript,
    /// A test harness executable compiled with `--test` (unit or integration
    /// test), run by `openbuild test`.
    Test,
}

/// A compile-time dependency of a unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitDependency {
    /// Name the dependency is referred to by (`--extern <name>=...`).
    pub extern_name: String,
    /// Package that provides the library.
    pub package: PackageKey,
}

/// A single compilation unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    /// Package the unit belongs to.
    pub package: PackageKey,
    /// Rust crate name.
    pub crate_name: String,
    /// Artifact kind.
    pub crate_type: CrateType,
    /// Rust edition.
    pub edition: Edition,
    /// Root source file.
    pub src_path: PathBuf,
    /// Directory of the package manifest.
    pub package_root: PathBuf,
    /// Native library name declared via `package.links`, if any.
    pub links: Option<String>,
    /// Features enabled for the package, passed as `--cfg feature="..."`.
    pub features: BTreeSet<String>,
    /// Libraries this unit links against.
    pub dependencies: Vec<UnitDependency>,
    /// Normal dependency packages of this unit's package (used on build scripts
    /// so `DEP_<LINKS>_<KEY>` metadata from direct normal dependencies is
    /// visible when `build.rs` runs).
    pub linked_dependencies: Vec<PackageKey>,
    /// Final artifact, when it is known in advance (binaries and build
    /// scripts). Library artifacts are named deterministically with the unit's
    /// `-C extra-filename=-<hash>` during scheduling.
    pub output: Option<PathBuf>,
    /// Whether the unit's source is a procedural-macro crate. Test harnesses
    /// compiled from proc-macro sources need the `proc_macro` extern even
    /// though they are linked as executables.
    pub is_proc_macro_source: bool,
    /// Whether the unit belongs to the build graph (build scripts, proc
    /// macros and everything they depend on). Those units use the
    /// `build-override` profile and are always fully built, even during
    /// `openbuild check`. A package needed in both graphs earns one unit
    /// per graph, mirroring Cargo.
    pub in_build_graph: bool,
}

/// Outcome of a build or check run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildReport {
    /// Number of units actually compiled during this run.
    pub compiled: usize,
    /// Number of units skipped because their fingerprint was still fresh.
    pub cached: usize,
}

impl BuildReport {
    /// Total number of units processed (`compiled + cached`).
    #[must_use]
    pub fn total(self) -> usize {
        self.compiled + self.cached
    }
}

/// How compiler diagnostics are reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MessageFormat {
    /// Human-readable diagnostics on standard error (the default).
    #[default]
    Human,
    /// Cargo-compatible `compiler-message` JSON lines on standard output.
    ///
    /// This is the format rust-analyzer's flycheck consumes.
    Json,
}

/// Outcome of running the doctests of one library target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctestOutcome {
    /// Library crate the doctests belong to.
    pub crate_name: String,
    /// Whether the doctest harness exited successfully.
    pub success: bool,
    /// Captured standard output (the harness report).
    pub stdout: String,
    /// Captured standard error (compile diagnostics).
    pub stderr: String,
}

/// A resolved build session: the inputs a build plan is made from.
#[derive(Debug)]
pub struct Session<'a> {
    /// Workspace being built.
    pub workspace: &'a Workspace,
    /// Resolved dependency graph.
    pub resolution: &'a Resolution,
    /// Discovered toolchain.
    pub toolchain: &'a Toolchain,
    /// Platform being targeted.
    pub platform: &'a Platform,
}

impl<'a> Session<'a> {
    /// Creates a session.
    #[must_use]
    pub fn new(
        workspace: &'a Workspace,
        resolution: &'a Resolution,
        toolchain: &'a Toolchain,
        platform: &'a Platform,
    ) -> Self {
        Self {
            workspace,
            resolution,
            toolchain,
            platform,
        }
    }

    /// Loads every package in the session: workspace members plus registry,
    /// Git and path dependencies.
    ///
    /// # Errors
    ///
    /// Returns an error when a package source is missing or a manifest cannot
    /// be loaded.
    pub fn packages(&self) -> Result<BTreeMap<PackageKey, Package>, BuildError> {
        load_packages(self.workspace, self.resolution, &Platform::host())
    }

    /// Plans the build of the session.
    ///
    /// # Errors
    ///
    /// See [`BuildPlan::new`].
    pub fn plan(
        &self,
        profile: Profile,
        target_dir: impl Into<PathBuf>,
    ) -> Result<BuildPlan, BuildError> {
        BuildPlan::new(
            self.workspace,
            self.resolution,
            profile,
            target_dir,
            self.platform,
        )
    }
}

/// Name of the lock file kept in the target directory.
pub const TARGET_LOCK_FILE: &str = ".openbuild-lock";

/// Exclusive lock on a target directory.
///
/// The lock is released when the value is dropped. Several Git worktrees can
/// share one target directory (`--target-dir`); the lock serializes their
/// builds instead of letting them corrupt each other's fingerprints.
#[derive(Debug)]
pub struct TargetLock {
    // Holding the open file keeps the lock; dropping it releases the lock.
    _file: std::fs::File,
}

impl TargetLock {
    /// Acquires the lock, waiting if another process holds it.
    ///
    /// # Errors
    ///
    /// Returns an error when the lock file cannot be created or locked.
    pub fn acquire(target_dir: &Path) -> Result<Self, BuildError> {
        std::fs::create_dir_all(target_dir).map_err(|source| BuildError::Io {
            path: target_dir.to_path_buf(),
            source,
        })?;
        let path = target_dir.join(TARGET_LOCK_FILE);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|source| BuildError::Io {
                path: path.clone(),
                source,
            })?;

        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                eprintln!(
                    "openbuild: waiting for the lock on {}",
                    target_dir.display()
                );
                file.lock().map_err(|source| BuildError::Io {
                    path: path.clone(),
                    source,
                })?;
            }
            Err(std::fs::TryLockError::Error(source)) => {
                return Err(BuildError::Io { path, source });
            }
        }

        Ok(Self { _file: file })
    }
}

/// An ordered set of compilation units.
#[derive(Debug, Clone)]
pub struct BuildPlan {
    pub(crate) units: Vec<Unit>,
    /// Workspace member packages (the roots of the build).
    pub(crate) roots: BTreeSet<PackageKey>,
    pub(crate) profile: Profile,
    pub(crate) profiles: BTreeMap<String, ManifestProfile>,
    pub(crate) target_dir: PathBuf,
    /// Optional dependencies activated by features (`dep:` entries), per
    /// package. The resolver does not expand registry packages' features, so
    /// the engine computes them and links the activated optional
    /// dependencies into each unit's extern list.
    pub(crate) activated_optional: BTreeMap<PackageKey, BTreeSet<String>>,
    /// Full package metadata by key, available to build scripts and later
    /// commands (docs, packaging).
    pub(crate) packages: BTreeMap<PackageKey, Package>,
    /// Single-core preset: one codegen unit per crate, no LTO, no incremental
    /// compilation (see [`BuildPlan::with_single_core`]).
    pub(crate) single_core: bool,
    /// Alternate codegen backend name (`cranelift`); `None` uses LLVM.
    pub(crate) codegen_backend: Option<String>,
}

impl BuildPlan {
    /// Plans the build of every package in `resolution`.
    ///
    /// Units are ordered so that each one only depends on earlier units.
    ///
    /// # Errors
    ///
    /// Returns an error when the resolution contains unresolved or Git
    /// packages, a source is missing from the pool, a manifest cannot be
    /// loaded, or the package graph has a cycle.
    #[allow(clippy::too_many_lines)] // one linear pass over the unit graph, kept together for readability
    pub fn new(
        workspace: &Workspace,
        resolution: &Resolution,
        profile: Profile,
        target_dir: impl Into<PathBuf>,
        platform: &Platform,
    ) -> Result<Self, BuildError> {
        let plan_trace = std::env::var_os("OPENBUILD_TRACE").is_some();
        let plan_clock = std::time::Instant::now();
        let packages = load_packages(workspace, resolution, platform)?;
        if std::env::var_os("OPENBUILD_TRACE").is_some() {
            eprintln!("[trace] plan.load_packages: {:?}", plan_clock.elapsed());
        }

        for key in resolution.packages.keys() {
            if key.version.is_none() || !packages.contains_key(key) {
                return Err(BuildError::UnsupportedSource {
                    package: key.to_string(),
                });
            }
        }

        // Build scripts run with their package root as the working directory,
        // so every path handed to them (OUT_DIR, artifacts) must be absolute.
        let target_dir = target_dir.into();
        let target_dir = if target_dir.is_absolute() {
            target_dir
        } else {
            std::env::current_dir()
                .map_err(|source| BuildError::Io {
                    path: target_dir.clone(),
                    source,
                })?
                .join(target_dir)
        };

        // Feature activation must happen before ordering: `dep:` entries can
        // pull in optional dependencies the resolver's edge set does not
        // carry, and those edges must be part of the topological order or
        // units reference not-yet-computed dependency hashes.
        let (features, activated) = feature_sets(&packages, resolution, platform)?;
        let extra_edges = activated_edges(&packages, resolution, &activated, platform)?;
        let order = topological_order(&packages, resolution, &extra_edges)?;
        if plan_trace {
            eprintln!("[trace] plan.features+order: {:?}", plan_clock.elapsed());
        }
        // The resolved graph records a dependency for every target, so it also
        // holds crates that never compile here (unix-only helpers, wasm shims,
        // ...). Only packages reachable from a root through the same
        // target- and feature-filtered edges the units use earn compilation
        // units; the rest are skipped, mirroring Cargo's unit graph.
        let applicable = applicable_packages(
            &packages,
            resolution,
            &features,
            &activated,
            &extra_edges,
            platform,
        )?;
        // Build-graph packages (build scripts, proc macros and everything
        // they pull in) use the `build-override` profile. A package that
        // also serves the target graph needs a second unit compiled under
        // the normal profile.
        let build_graph = full_build_set(&packages, resolution);
        let normal_graph = normal_graph_packages(
            &packages,
            resolution,
            &features,
            &activated,
            &extra_edges,
            platform,
        )?;
        // Only workspace members contribute binaries; dependency packages'
        // `[[bin]]` targets are never built (Cargo builds bins only for the
        // packages selected on the command line). Synthetic resolutions with
        // no roots treat every package as a root.
        let roots: BTreeSet<PackageKey> = if resolution.roots.is_empty() {
            packages.keys().cloned().collect()
        } else {
            resolution.roots.iter().cloned().collect()
        };
        if plan_trace {
            eprintln!("[trace] plan.graphs: {:?}", plan_clock.elapsed());
        }
        let bin_dir = target_dir.join(profile.directory());
        let mut units = Vec::new();

        for key in &order {
            if !applicable.contains(key) {
                continue;
            }
            let package = &packages[key];
            let enabled = if key.source.is_none() {
                resolution
                    .packages
                    .get(key)
                    .map(|resolved| resolved.features.clone())
                    .unwrap_or_default()
            } else {
                features.get(key).cloned().unwrap_or_default()
            };
            let activated_optional = activated.get(key).cloned().unwrap_or_default();

            if let Some(script) = package
                .targets
                .iter()
                .find(|target| target.kind == TargetKind::BuildScript)
            {
                let dependencies = unit_dependencies(
                    package,
                    key,
                    resolution,
                    &packages,
                    &[DependencyKind::Build],
                    platform,
                    &activated_optional,
                    &enabled,
                )?;
                let linked_dependencies: Vec<PackageKey> = unit_dependencies(
                    package,
                    key,
                    resolution,
                    &packages,
                    &[DependencyKind::Normal],
                    platform,
                    &activated_optional,
                    &enabled,
                )?
                .into_iter()
                .map(|dep| dep.package)
                .collect();
                let output = target_dir
                    .join(profile.directory())
                    .join("build")
                    .join(format!("{}-{}", package.name, version_stamp(key)))
                    .join(format!("build-script-build{EXE_SUFFIX}"));

                units.push(Unit {
                    package: key.clone(),
                    crate_name: "build_script_build".to_owned(),
                    crate_type: CrateType::BuildScript,
                    edition: package.edition,
                    src_path: package.root.join(&script.src_path),
                    package_root: package.root.clone(),
                    links: package.links.clone(),
                    features: enabled.clone(),
                    dependencies,
                    linked_dependencies,
                    output: Some(output),
                    is_proc_macro_source: false,
                    in_build_graph: true,
                });
            }

            if let Some(lib) = package
                .targets
                .iter()
                .find(|target| matches!(target.kind, TargetKind::Lib | TargetKind::ProcMacro))
            {
                let crate_name = lib.name.replace('-', "_");
                let crate_type = if lib.kind == TargetKind::ProcMacro {
                    CrateType::ProcMacro
                } else {
                    CrateType::Lib
                };
                let dependencies = unit_dependencies(
                    package,
                    key,
                    resolution,
                    &packages,
                    &[DependencyKind::Normal],
                    platform,
                    &activated_optional,
                    &enabled,
                )?;
                // Proc macros are host tools and always belong to the build
                // graph. Regular libraries are compiled once per graph they
                // are needed in: the target graph uses the profile as-is,
                // the build graph uses `build-override` (which clears `lto`,
                // so that rlib must not be shared with target-graph
                // dependents).
                let variants: Vec<bool> = if crate_type == CrateType::ProcMacro {
                    vec![true]
                } else {
                    let needs_normal = normal_graph.contains(key) || !build_graph.contains(key);
                    let needs_build = build_graph.contains(key);
                    match (needs_normal, needs_build) {
                        (true, true) => vec![false, true],
                        (false, true) => vec![true],
                        (true | false, false) => vec![false],
                    }
                };

                for in_build_graph in variants {
                    units.push(Unit {
                        package: key.clone(),
                        crate_name: crate_name.clone(),
                        crate_type,
                        edition: package.edition,
                        src_path: package.root.join(&lib.src_path),
                        package_root: package.root.clone(),
                        links: package.links.clone(),
                        features: enabled.clone(),
                        dependencies: dependencies.clone(),
                        linked_dependencies: Vec::new(),
                        output: None,
                        is_proc_macro_source: crate_type == CrateType::ProcMacro,
                        in_build_graph,
                    });
                }
            }

            let build_bins = roots.contains(key);
            for bin in package
                .targets
                .iter()
                .filter(|target| build_bins && target.kind == TargetKind::Bin)
            {
                let crate_name = bin.name.replace('-', "_");
                let mut dependencies = unit_dependencies(
                    package,
                    key,
                    resolution,
                    &packages,
                    &[DependencyKind::Normal],
                    platform,
                    &activated_optional,
                    &enabled,
                )?;

                if let Some(lib) = package
                    .targets
                    .iter()
                    .find(|target| matches!(target.kind, TargetKind::Lib | TargetKind::ProcMacro))
                {
                    dependencies.push(UnitDependency {
                        extern_name: lib.name.replace('-', "_"),
                        package: key.clone(),
                    });
                    dependencies.sort_by(|left, right| left.extern_name.cmp(&right.extern_name));
                    dependencies.dedup_by(|left, right| left.extern_name == right.extern_name);
                }

                units.push(Unit {
                    package: key.clone(),
                    crate_name,
                    crate_type: CrateType::Bin,
                    edition: package.edition,
                    src_path: package.root.join(&bin.src_path),
                    package_root: package.root.clone(),
                    links: package.links.clone(),
                    features: enabled.clone(),
                    dependencies,
                    linked_dependencies: Vec::new(),
                    output: Some(bin_dir.join(format!("{}{}", bin.name, EXE_SUFFIX))),
                    is_proc_macro_source: false,
                    in_build_graph: false,
                });
            }
        }

        Ok(Self {
            units,
            roots,
            profile,
            profiles: workspace.profiles.clone(),
            target_dir,
            activated_optional: activated,
            packages,
            single_core: false,
            codegen_backend: None,
        })
    }

    /// Enables the single-core preset: every unit compiles with one codegen
    /// unit, LTO is disabled and incremental compilation is skipped. Callers
    /// pairing this with parallelism should also limit `jobs` (the CLI's
    /// `--single-core` runs `-j 1`).
    #[must_use]
    pub fn with_single_core(mut self, enabled: bool) -> Self {
        self.single_core = enabled;
        self
    }

    /// Selects an alternate codegen backend (`cranelift` or `llvm`).
    ///
    /// # Errors
    ///
    /// Returns an error for unknown backends or when `toolchain` cannot load
    /// the requested backend (stable toolchains and toolchains without the
    /// backend component installed are rejected up front instead of failing
    /// inside every `rustc` invocation).
    pub fn with_codegen_backend(
        mut self,
        toolchain: &Toolchain,
        backend: &str,
    ) -> Result<Self, BuildError> {
        let backend = backend.to_ascii_lowercase();
        if !matches!(backend.as_str(), "llvm" | "cranelift") {
            return Err(BuildError::UnsupportedCodegenBackend {
                backend,
                reason: "supported backends are `llvm` and `cranelift`".to_owned(),
            });
        }
        if !toolchain.supports_codegen_backend(&backend) {
            let reason = if toolchain.is_nightly() {
                format!(
                    "the `rustc-codegen-cranelift-{}` component is not installed in {}",
                    toolchain.host(),
                    toolchain.sysroot().display()
                )
            } else {
                format!(
                    "Cranelift needs a nightly toolchain because the backend is selected with `-Z codegen-backend`; active rustc is {}",
                    toolchain.version()
                )
            };
            return Err(BuildError::UnsupportedCodegenBackend { backend, reason });
        }
        self.codegen_backend = (backend != "llvm").then_some(backend);
        Ok(self)
    }

    /// Units in compilation order.
    #[must_use]
    pub fn units(&self) -> &[Unit] {
        &self.units
    }

    /// Directory holding this plan's artifacts.
    #[must_use]
    pub fn target_dir(&self) -> &Path {
        &self.target_dir
    }

    /// Paths of the executables this plan produces.
    #[must_use]
    pub fn executables(&self) -> Vec<PathBuf> {
        self.units
            .iter()
            .filter(|unit| unit.crate_type == CrateType::Bin)
            .filter_map(|unit| unit.output.clone())
            .collect()
    }

    /// Paths of the test harness executables this plan produces.
    ///
    /// Empty unless [`BuildPlan::with_test_units`] was called first.
    #[must_use]
    pub fn test_executables(&self) -> Vec<PathBuf> {
        self.units
            .iter()
            .filter(|unit| unit.crate_type == CrateType::Test)
            .filter_map(|unit| unit.output.clone())
            .collect()
    }

    /// Appends test harness units for every workspace root package.
    ///
    /// Mirrors Cargo's test targets: a `--test` compilation of each lib and
    /// bin target (unit tests) plus one unit per `tests/*.rs` file
    /// (integration tests). Only workspace roots get test units because only
    /// their dev-dependencies are resolved.
    ///
    /// # Errors
    ///
    /// Returns an error when a package source is missing, a manifest cannot
    /// be loaded, or a dependency declaration has no resolved package.
    #[allow(clippy::too_many_lines)] // one linear pass per root package, kept together for readability
    pub fn with_test_units(
        &mut self,
        workspace: &Workspace,
        resolution: &Resolution,
        platform: &Platform,
    ) -> Result<(), BuildError> {
        let packages = load_packages(workspace, resolution, platform)?;
        let deps_dir = self.target_dir.join(self.profile.directory()).join("deps");
        let mut used_names: BTreeSet<String> = BTreeSet::new();

        for key in &resolution.roots {
            let Some(package) = packages.get(key) else {
                continue;
            };
            let enabled = resolution
                .packages
                .get(key)
                .map(|resolved| resolved.features.clone())
                .unwrap_or_default();
            let activated_optional = self
                .activated_optional
                .get(key)
                .cloned()
                .unwrap_or_default();

            let lib = package
                .targets
                .iter()
                .find(|target| matches!(target.kind, TargetKind::Lib | TargetKind::ProcMacro));

            // Unit tests of the lib target.
            if let Some(lib) = lib {
                let dependencies = unit_dependencies(
                    package,
                    key,
                    resolution,
                    &packages,
                    &[DependencyKind::Normal],
                    platform,
                    &activated_optional,
                    &enabled,
                )?;
                let output =
                    test_output_path(&deps_dir, &lib.name.replace('-', "_"), key, &mut used_names);
                self.units.push(Unit {
                    package: key.clone(),
                    crate_name: lib.name.replace('-', "_"),
                    crate_type: CrateType::Test,
                    edition: package.edition,
                    src_path: package.root.join(&lib.src_path),
                    package_root: package.root.clone(),
                    links: package.links.clone(),
                    features: enabled.clone(),
                    dependencies,
                    linked_dependencies: Vec::new(),
                    output: Some(output),
                    is_proc_macro_source: lib.kind == TargetKind::ProcMacro,
                    in_build_graph: false,
                });
            }

            // Unit tests of each bin target.
            for bin in package
                .targets
                .iter()
                .filter(|target| target.kind == TargetKind::Bin)
            {
                let mut dependencies = unit_dependencies(
                    package,
                    key,
                    resolution,
                    &packages,
                    &[DependencyKind::Normal],
                    platform,
                    &activated_optional,
                    &enabled,
                )?;
                if let Some(lib) = lib {
                    dependencies.push(UnitDependency {
                        extern_name: lib.name.replace('-', "_"),
                        package: key.clone(),
                    });
                    dependencies.sort_by(|left, right| left.extern_name.cmp(&right.extern_name));
                    dependencies.dedup_by(|left, right| left.extern_name == right.extern_name);
                }
                let output =
                    test_output_path(&deps_dir, &bin.name.replace('-', "_"), key, &mut used_names);
                self.units.push(Unit {
                    package: key.clone(),
                    crate_name: bin.name.replace('-', "_"),
                    crate_type: CrateType::Test,
                    edition: package.edition,
                    src_path: package.root.join(&bin.src_path),
                    package_root: package.root.clone(),
                    links: package.links.clone(),
                    features: enabled.clone(),
                    dependencies,
                    linked_dependencies: Vec::new(),
                    output: Some(output),
                    is_proc_macro_source: false,
                    in_build_graph: false,
                });
            }

            // Integration tests: one harness per `tests/*.rs` file, linked
            // against the package lib and its dev-dependencies.
            for test in package
                .targets
                .iter()
                .filter(|target| target.kind == TargetKind::Test)
            {
                let mut dependencies = unit_dependencies(
                    package,
                    key,
                    resolution,
                    &packages,
                    &[DependencyKind::Normal, DependencyKind::Dev],
                    platform,
                    &activated_optional,
                    &enabled,
                )?;
                if let Some(lib) = lib {
                    dependencies.push(UnitDependency {
                        extern_name: lib.name.replace('-', "_"),
                        package: key.clone(),
                    });
                    dependencies.sort_by(|left, right| left.extern_name.cmp(&right.extern_name));
                    dependencies.dedup_by(|left, right| left.extern_name == right.extern_name);
                }
                let crate_name = test.name.replace('-', "_");
                let output = test_output_path(&deps_dir, &crate_name, key, &mut used_names);
                self.units.push(Unit {
                    package: key.clone(),
                    crate_name,
                    crate_type: CrateType::Test,
                    edition: package.edition,
                    src_path: package.root.join(&test.src_path),
                    package_root: package.root.clone(),
                    links: package.links.clone(),
                    features: enabled.clone(),
                    dependencies,
                    linked_dependencies: Vec::new(),
                    output: Some(output),
                    is_proc_macro_source: false,
                    in_build_graph: false,
                });
            }
        }

        Ok(())
    }

    /// Compiles every unit using the default parallel job count.
    ///
    /// # Errors
    ///
    /// Returns the compiler diagnostics of the first unit that fails.
    pub fn build(&self, toolchain: &Toolchain) -> Result<BuildReport, BuildError> {
        self.build_with_jobs(toolchain, default_jobs())
    }

    /// Compiles every unit using up to `jobs` concurrent `rustc` invocations.
    ///
    /// # Errors
    ///
    /// Returns the compiler diagnostics of the first unit that fails.
    pub fn build_with_jobs(
        &self,
        toolchain: &Toolchain,
        jobs: usize,
    ) -> Result<BuildReport, BuildError> {
        scheduler::execute_plan(
            self,
            toolchain,
            BuildMode::Build,
            jobs,
            MessageFormat::Human,
        )
    }

    /// Compiles every unit using up to `jobs` concurrent `rustc` invocations,
    /// reporting diagnostics in `format`.
    ///
    /// # Errors
    ///
    /// Returns the compiler diagnostics of the first unit that fails.
    pub fn build_with_format(
        &self,
        toolchain: &Toolchain,
        jobs: usize,
        format: MessageFormat,
    ) -> Result<BuildReport, BuildError> {
        scheduler::execute_plan(self, toolchain, BuildMode::Build, jobs, format)
    }

    /// Type-checks every unit, emitting metadata only (like `cargo check`).
    ///
    /// Build scripts and proc-macros (plus their dependencies) are still fully
    /// built because scripts execute and proc-macros are loaded by `rustc`.
    ///
    /// # Errors
    ///
    /// Returns the compiler diagnostics of the first unit that fails.
    pub fn check(&self, toolchain: &Toolchain) -> Result<BuildReport, BuildError> {
        self.check_with_jobs(toolchain, default_jobs())
    }

    /// Type-checks every unit using up to `jobs` concurrent `rustc` invocations.
    ///
    /// # Errors
    ///
    /// Returns the compiler diagnostics of the first unit that fails.
    pub fn check_with_jobs(
        &self,
        toolchain: &Toolchain,
        jobs: usize,
    ) -> Result<BuildReport, BuildError> {
        scheduler::execute_plan(
            self,
            toolchain,
            BuildMode::Check,
            jobs,
            MessageFormat::Human,
        )
    }

    /// Type-checks every unit using up to `jobs` concurrent `rustc`
    /// invocations, reporting diagnostics in `format`.
    ///
    /// # Errors
    ///
    /// Returns the compiler diagnostics of the first unit that fails.
    pub fn check_with_format(
        &self,
        toolchain: &Toolchain,
        jobs: usize,
        format: MessageFormat,
    ) -> Result<BuildReport, BuildError> {
        scheduler::execute_plan(self, toolchain, BuildMode::Check, jobs, format)
    }

    /// Runs the library doctests of every workspace member via `rustdoc --test`.
    ///
    /// Build the plan first (for example with [`BuildPlan::build`]): doctests
    /// link against the rlibs that build produced.
    ///
    /// # Errors
    ///
    /// Returns an error when `rustdoc` cannot be started.
    pub fn run_doctests(
        &self,
        toolchain: &Toolchain,
        filter: Option<&str>,
        args: &[String],
    ) -> Result<Vec<DoctestOutcome>, BuildError> {
        scheduler::run_doctests(self, toolchain, filter, args)
    }

    /// Runs an executable produced by this plan and waits for it.
    ///
    /// # Errors
    ///
    /// Returns an error when the executable cannot be started or exits
    /// unsuccessfully.
    pub fn run(&self, executable: &Path, args: &[String]) -> Result<(), BuildError> {
        let status = Command::new(executable)
            .args(args)
            .status()
            .map_err(|source| BuildError::Execute {
                path: executable.to_path_buf(),
                source,
            })?;

        if status.success() {
            Ok(())
        } else {
            Err(BuildError::RunFailed {
                path: executable.to_path_buf(),
                status: status.to_string(),
            })
        }
    }

    /// Directory `OUT_DIR` points to for packages with a build script.
    pub(crate) fn build_out_dir(&self, key: &PackageKey) -> PathBuf {
        self.target_dir
            .join(self.profile.directory())
            .join("build")
            .join(format!("{}-{}", key.name, version_stamp(key)))
            .join("out")
    }

    /// Runs a compiled build script and parses its directives.
    pub(crate) fn run_build_script(
        &self,
        unit: &Unit,
        toolchain: &Toolchain,
        jobserver: Option<&jobserver::Client>,
        dep_metadata: &[(String, String)],
        rustflags: &[String],
    ) -> Result<BuildScriptOutput, BuildError> {
        let executable = unit
            .output
            .as_deref()
            .ok_or_else(|| BuildError::MissingArtifact {
                crate_name: unit.crate_name.clone(),
            })?;
        let out_dir = executable
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("out");
        std::fs::create_dir_all(&out_dir).map_err(|source| BuildError::Io {
            path: out_dir.clone(),
            source,
        })?;

        let manifest_dir = &unit.package_root;
        let version = package_version(&unit.package);
        let major = version_part(&unit.package, 0);
        let minor = version_part(&unit.package, 1);
        let patch = version_part(&unit.package, 2);
        let pre = version_pre(&unit.package);

        // Cargo always exports the `CARGO_PKG_*` metadata variables (empty
        // when the manifest omits them); build scripts like `built` expect
        // them to be present.
        let metadata = self.packages.get(&unit.package);
        let authors = metadata
            .map(|package| package.authors.join(":"))
            .unwrap_or_default();
        let description = metadata
            .and_then(|package| package.description.clone())
            .unwrap_or_default();
        let homepage = metadata
            .and_then(|package| package.homepage.clone())
            .unwrap_or_default();
        let license = metadata
            .and_then(|package| package.license.clone())
            .unwrap_or_default();
        let repository = metadata
            .and_then(|package| package.repository.clone())
            .unwrap_or_default();
        let profile = self.profile.directory();
        let release = self.profile == Profile::Release;

        let mut command = Command::new(executable);
        if let Some(server) = jobserver {
            server.configure(&mut command);
        }
        command
            .current_dir(manifest_dir)
            .env("OUT_DIR", &out_dir)
            .env("CARGO_MANIFEST_DIR", manifest_dir)
            .env("CARGO_MANIFEST_PATH", manifest_dir.join("Cargo.toml"))
            .env("CARGO_PKG_NAME", &unit.package.name)
            .env("CARGO_PKG_VERSION", &version)
            .env("CARGO_PKG_VERSION_MAJOR", major)
            .env("CARGO_PKG_VERSION_MINOR", minor)
            .env("CARGO_PKG_VERSION_PATCH", patch)
            .env("CARGO_PKG_VERSION_PRE", pre)
            .env("CARGO_PKG_AUTHORS", &authors)
            .env("CARGO_PKG_DESCRIPTION", &description)
            .env("CARGO_PKG_HOMEPAGE", &homepage)
            .env("CARGO_PKG_LICENSE", &license)
            .env("CARGO_PKG_REPOSITORY", &repository)
            .env("RUSTDOC", toolchain.rustdoc())
            .env("TARGET", toolchain.host())
            .env("HOST", toolchain.host())
            .env("PROFILE", profile)
            .env("OPT_LEVEL", if release { "3" } else { "0" })
            .env("DEBUG", if release { "false" } else { "true" })
            .env("RUSTC", toolchain.rustc())
            .env("NUM_JOBS", default_jobs().to_string())
            .env("CARGO_ENCODED_RUSTFLAGS", rustflags.join("\u{1f}"));

        for (name, value) in toolchain.cargo_cfg_env() {
            command.env(name, value);
        }

        for feature in &unit.features {
            command.env(
                format!(
                    "CARGO_FEATURE_{}",
                    feature.to_ascii_uppercase().replace('-', "_")
                ),
                "1",
            );
        }

        for (name, value) in dep_metadata {
            command.env(name, value);
        }

        if let Some(links) = &unit.links {
            command.env("CARGO_MANIFEST_LINKS", links);
        }

        let output = command.output().map_err(|source| BuildError::Execute {
            path: executable.to_path_buf(),
            source,
        })?;

        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.trim().is_empty() {
            eprint!("{stderr}");
        }

        if !output.status.success() {
            return Err(BuildError::BuildScript {
                package: unit.package.to_string(),
                stderr: stderr.into_owned(),
            });
        }

        Ok(parse_output(&String::from_utf8_lossy(&output.stdout)))
    }
}

fn default_jobs() -> usize {
    std::thread::available_parallelism().map_or(4, std::num::NonZero::get)
}

/// Loads packages for every entry of the resolution.
///
/// Local packages come from the filesystem; registry packages come from the
/// content-addressed source pool populated by `openbuild fetch`.
fn load_packages(
    workspace: &Workspace,
    resolution: &Resolution,
    platform: &Platform,
) -> Result<BTreeMap<PackageKey, Package>, BuildError> {
    let mut packages: BTreeMap<PackageKey, Package> = workspace_packages(workspace)?
        .into_iter()
        .map(|package| (PackageKey::local(&package), package))
        .collect();

    let config = PkgConfig::from_env();
    let mut registry_keys: Vec<&PackageKey> = Vec::new();

    load_git_packages(resolution, &config.home, &mut packages)?;
    for key in resolution.packages.keys().filter(|key| {
        key.source
            .as_deref()
            .is_some_and(|s| !s.starts_with("git+"))
    }) {
        let source = key.source.as_deref().unwrap_or_default();
        if !source.starts_with("registry+") {
            return Err(BuildError::UnsupportedSource {
                package: key.to_string(),
            });
        }
        registry_keys.push(key);
    }
    // One walk per Git checkout: several packages can live in the same
    // repository, and re-scanning the tree for each one is pure overhead.
    if registry_keys.is_empty() {
        return Ok(packages);
    }

    let pool = SourcePool::new(config.source_pool())?;
    let mut manifest_cache =
        manifest_cache::ManifestCache::open(&config.home.join("cache").join("manifests"));
    let lockfile = workspace
        .load_lockfile()?
        .ok_or_else(|| BuildError::MissingSource {
            package: registry_keys
                .first()
                .map(ToString::to_string)
                .unwrap_or_default(),
            pool: config.source_pool(),
        })?;

    // Index locked packages once: `Lockfile::package` scans linearly, and
    // thousands of lookups across a large dependency graph add up.
    let mut locked_by_name: std::collections::HashMap<
        (&str, Option<&semver::Version>),
        &openbuild_manifest::LockedPackage,
    > = std::collections::HashMap::new();
    for locked in &lockfile.packages {
        locked_by_name.insert((locked.name.as_str(), Some(&locked.version)), locked);
        locked_by_name.insert((locked.name.as_str(), None), locked);
    }
    let has_vendor_dir = workspace.root.join("vendor").is_dir();
    let pool_entries = pool_entry_names(&pool);
    for key in registry_keys {
        let Some(version) = &key.version else {
            return Err(BuildError::UnsupportedSource {
                package: key.to_string(),
            });
        };

        let locked = locked_by_name
            .get(&(key.name.as_str(), Some(version)))
            .copied()
            .ok_or_else(|| BuildError::MissingSource {
                package: key.to_string(),
                pool: config.source_pool(),
            })?;
        let checksum = locked
            .checksum
            .as_deref()
            .ok_or_else(|| BuildError::MissingChecksum {
                package: key.to_string(),
            })?;
        // Vendored sources win: `openbuild vendor` copies the pool
        // directory into the workspace, and a vendored tree must never
        // fall back to the shared pool (it may be patched). Vendored
        // manifests bypass the checksum cache for the same reason.
        if has_vendor_dir {
            let vendored = workspace
                .root
                .join("vendor")
                .join(format!("{}-{}", key.name, version));
            if vendored.is_dir() {
                let package = openbuild_manifest::load_package(&vendored)?;
                packages.insert(key.clone(), package);
                continue;
            }
        }
        if !pool_entries.contains(checksum) {
            return Err(BuildError::MissingSource {
                package: key.to_string(),
                pool: config.source_pool(),
            });
        }
        let directory = pool.root().join(checksum);
        let package = load_registry_package(&directory, checksum, &mut manifest_cache)?;
        packages.insert(key.clone(), package);
    }

    // Filter out target-specific packages that don't apply to the current
    // platform. For example, objc2-core-video is macOS/iOS-only and should
    // not be compiled on Windows.
    // Note: unit_dependencies already filters target-specific deps, so this
    // is a secondary safeguard.
    let _ = platform; // Suppress unused warning for now

    Ok(packages)
}

/// Names of directory entries in the pool, read once so per-package
/// existence checks avoid hundreds of individual `is_dir` stats.
fn pool_entry_names(pool: &SourcePool) -> BTreeSet<String> {
    std::fs::read_dir(pool.root())
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// Loads a registry package manifest, caching the parsed package in the
/// shared [`manifest_cache::ManifestCache`] under `<home>/cache/manifests`.
/// The checksum keys immutable `.crate` contents, so entries never go stale.
fn load_registry_package(
    directory: &Path,
    checksum: &str,
    cache: &mut manifest_cache::ManifestCache,
) -> Result<Package, BuildError> {
    if let Some(mut package) = cache.get(checksum) {
        package.root = directory.to_path_buf();
        package.manifest_path = directory.join("Cargo.toml");
        return Ok(package);
    }
    let package = openbuild_manifest::load_package(directory)?;
    cache.insert(checksum, &package);
    Ok(package)
}

/// Loads every Git-sourced package in `resolution`, walking each checkout
/// once (several packages can live in the same repository).
fn load_git_packages(
    resolution: &Resolution,
    home: &Path,
    packages: &mut BTreeMap<PackageKey, Package>,
) -> Result<(), BuildError> {
    let mut git_checkouts: BTreeMap<PathBuf, BTreeMap<String, Package>> = BTreeMap::new();
    for key in resolution
        .packages
        .keys()
        .filter(|key| key.source.is_some())
    {
        let source = key.source.as_deref().unwrap_or_default();
        if !source.starts_with("git+") {
            continue;
        }
        let checkout = git_checkout_path(source, home);
        let index = match git_checkouts.entry(checkout.clone()) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                if !checkout.is_dir() {
                    return Err(BuildError::MissingSource {
                        package: key.to_string(),
                        pool: checkout,
                    });
                }
                entry.insert(load_git_index(&checkout, home)?)
            }
        };
        let package = index
            .get(&key.name)
            .cloned()
            .ok_or_else(|| BuildError::MissingSource {
                package: key.to_string(),
                pool: checkout.clone(),
            })?;
        packages.insert(key.clone(), package);
    }
    Ok(())
}

/// Loads a Git package from the checkout `openbuild fetch` materialized.
///
/// Checkouts live under `<home>/git/checkouts/<sha256 of "url#rev">`; a
/// checkout can hold a whole repository, so the package is located by name.
#[cfg(test)]
fn load_git_package(key: &PackageKey, source: &str, home: &Path) -> Result<Package, BuildError> {
    let checkout = git_checkout_path(source, home);
    if !checkout.is_dir() {
        return Err(BuildError::MissingSource {
            package: key.to_string(),
            pool: checkout,
        });
    }
    index_git_checkout(&checkout)?
        .remove(&key.name)
        .ok_or_else(|| BuildError::MissingSource {
            package: key.to_string(),
            pool: checkout,
        })
}

/// Directory holding the checkout for a `git+URL?branch=x#rev` source.
fn git_checkout_path(source: &str, home: &Path) -> PathBuf {
    let mut checkout = home.join("git").join("checkouts");
    if let Some((url, revision)) = split_git_source(source) {
        checkout = checkout.join(sha256_hex(format!("{url}#{revision}").as_bytes()));
    }
    checkout
}

/// Loads (or builds and caches) the package index of a Git checkout.
///
/// A checkout is addressed by `url#revision`, so its contents are immutable;
/// the parsed packages are cached under `<home>/cache/git-manifests` next to
/// the registry manifest cache and revalidated only against the checkout
/// directory name.
fn load_git_index(checkout: &Path, home: &Path) -> Result<BTreeMap<String, Package>, BuildError> {
    let cache_key = checkout
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or_default();
    let cache_path = home
        .join("cache")
        .join("git-manifests")
        .join(format!("{cache_key}.bin"));
    if !cache_key.is_empty()
        && let Ok(bytes) = std::fs::read(&cache_path)
        && let Ok(index) = bincode::deserialize::<BTreeMap<String, Package>>(&bytes)
    {
        return Ok(index);
    }
    let index = index_git_checkout(checkout)?;
    if !cache_key.is_empty()
        && let Ok(encoded) = bincode::serialize(&index)
    {
        if let Some(parent) = cache_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let temp = cache_path.with_extension(format!("bin.tmp{}", std::process::id()));
        if std::fs::write(&temp, encoded).is_ok() {
            let _ = std::fs::rename(&temp, &cache_path);
        }
    }
    Ok(index)
}

/// Parses every package in a Git checkout once, keyed by name.
///
/// A checkout can hold a whole repository (including path dependencies that
/// are separate packages), and several locked packages may come from it, so
/// the tree is walked and every manifest parsed a single time per checkout.
fn index_git_checkout(root: &Path) -> Result<BTreeMap<String, Package>, BuildError> {
    fn walk(directory: &Path, index: &mut BTreeMap<String, Package>) -> Result<(), BuildError> {
        if directory.join("Cargo.toml").is_file()
            && let Ok(package) = openbuild_manifest::load_package(directory)
        {
            index.entry(package.name.clone()).or_insert(package);
        }
        let entries = std::fs::read_dir(directory).map_err(|source| BuildError::Io {
            path: directory.to_path_buf(),
            source,
        })?;
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            let file_name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
            if path.is_dir() && !matches!(file_name, "target" | ".git") {
                walk(&path, index)?;
            }
        }
        Ok(())
    }

    let mut index = BTreeMap::new();
    walk(root, &mut index)?;
    Ok(index)
}

/// Splits a lockfile Git source (`git+URL?branch=x#rev`) into URL and revision.
fn split_git_source(source: &str) -> Option<(String, String)> {
    let rest = source.strip_prefix("git+")?;
    let (url, revision) = rest.split_once('#')?;
    let url = url.split('?').next().unwrap_or(url);

    Some((url.to_owned(), revision.to_owned()))
}

/// Feature names enabled for registry packages, respecting `default-features = false`.
///
/// Local packages already carry unified features from `openbuild-resolve`.
///
/// Returns the enabled feature sets plus, per package, the names of the
/// optional dependencies that an enabled feature activates through `dep:`
/// entries. The resolver does not expand registry packages' features, so the
/// engine must do it here and feed the activated optional dependencies into
/// the unit extern lists.
#[allow(clippy::type_complexity)] // (enabled features, activated optional deps)
#[allow(clippy::too_many_lines)] // one fixpoint pass over the feature graph
fn feature_sets(
    packages: &BTreeMap<PackageKey, Package>,
    resolution: &Resolution,
    platform: &Platform,
) -> Result<
    (
        BTreeMap<PackageKey, BTreeSet<String>>,
        BTreeMap<PackageKey, BTreeSet<String>>,
    ),
    BuildError,
> {
    let mut enabled: BTreeMap<PackageKey, BTreeSet<String>> = BTreeMap::new();
    let mut activated: BTreeMap<PackageKey, BTreeSet<String>> = BTreeMap::new();
    let mut queue: VecDeque<(PackageKey, String)> = VecDeque::new();
    let mut revisits: BTreeSet<(PackageKey, String)> = BTreeSet::new();
    let host = Platform::host();

    // Seed from workspace root declarations (honoring `default-features`).
    for (key, resolved) in &resolution.packages {
        let Some(package) = packages.get(key) else {
            continue;
        };

        for declaration in &package.dependencies {
            // Dev-dependencies only apply to test/example/bench targets,
            // which `openbuild build` does not schedule; their feature
            // requests must not leak into the shared target-context feature
            // set (e.g. sha2's dev-dep on digest enables digest/dev, which
            // pulls blobby into every consumer).
            if declaration.kind == DependencyKind::Dev {
                continue;
            }
            if let Some(target) = declaration.target.as_deref() {
                let applicable = if declaration.kind == DependencyKind::Build {
                    &host
                } else {
                    platform
                };
                if !applicable.applies(target)? {
                    continue;
                }
            }

            let requirement = match &declaration.source {
                DependencySource::Registry { req, .. } => Some(req),
                DependencySource::Path { .. } | DependencySource::Git { .. } => None,
            };

            let Some(dependency) = resolved
                .dependencies
                .iter()
                .filter(|candidate| candidate.name == declaration.package_name())
                .find(|candidate| match (requirement, &candidate.version) {
                    (Some(req), Some(version)) => req.matches(version),
                    _ => true,
                })
            else {
                continue;
            };

            if declaration.default_features {
                queue.push_back((dependency.clone(), "default".to_owned()));
            }
            for feature in &declaration.features {
                queue.push_back((dependency.clone(), feature.clone()));
            }
        }
    }

    // Weak features (`dep?/x`) only forward when the dependency is activated
    // by another strong feature of the same parent (e.g. icu_provider's
    // `baked -> dep:zerotrie` before `alloc -> zerotrie?/alloc`). Queue order
    // is not deterministic, so iterate to a fixpoint: after each pass the
    // enabled features are re-propagated until nothing new activates.
    loop {
        let before_enabled: usize = enabled.values().map(BTreeSet::len).sum();
        let before_activated: usize = activated.values().map(BTreeSet::len).sum();

        while let Some((package_key, feature)) = queue.pop_front() {
            // `enabled` dedups, but allow one re-propagation per feature so
            // weak entries can catch up with strong activations that were
            // processed later in the previous pass.
            if !enabled
                .entry(package_key.clone())
                .or_default()
                .insert(feature.clone())
                && !revisits.insert((package_key.clone(), feature.clone()))
            {
                continue;
            }

            let Some(package) = packages.get(&package_key) else {
                continue;
            };
            let Some(entries) = package.features.get(&feature) else {
                // Implicit feature of an optional dependency, e.g. `dev =
                // ["blobby"]` where `blobby` is only an optional dependency. The
                // implicit feature pulls the dependency into the extern list;
                // entries suppressed via `dep:` shortcuts do not get one.
                if implicit_feature(package, &feature) {
                    activated
                        .entry(package_key.clone())
                        .or_default()
                        .insert(feature.clone());
                }
                continue;
            };

            for entry in entries {
                if let Some(dependency) = entry.strip_prefix("dep:") {
                    // `dep:x` links the optional dependency without creating the
                    // implicit `x` feature, so no cfg is enabled for it — but the
                    // dependency itself must be linked into the unit.
                    activated
                        .entry(package_key.clone())
                        .or_default()
                        .insert(dependency.to_owned());
                } else if let Some((dependency, requested)) = entry.split_once('/') {
                    let (dependency, weak) = dependency
                        .strip_suffix('?')
                        .map_or((dependency, false), |name| (name, true));

                    let resolved = resolution.packages.get(&package_key).and_then(|resolved| {
                        resolved
                            .dependencies
                            .iter()
                            .find(|candidate| candidate.name == dependency)
                            .cloned()
                    });

                    let Some(resolved) = resolved else {
                        continue;
                    };

                    if weak {
                        // Cargo semantics: `dep?/feature` only forwards the feature
                        // if the optional dependency is already active — being
                        // declared (and locked) is not enough. gpui's
                        // `x11 = ["scap?/x11"]` must not drag zed-scap in.
                        if !is_dep_active(package, &enabled, &activated, &package_key, dependency) {
                            continue;
                        }
                    } else {
                        // Strong feature-on-dep (`dep/feature`) activates the
                        // dependency itself, not just its feature.
                        activated
                            .entry(package_key.clone())
                            .or_default()
                            .insert(dependency.to_owned());
                    }

                    queue.push_back((resolved, requested.to_owned()));
                } else {
                    queue.push_back((package_key.clone(), entry.clone()));
                }
            }
        }

        let after_enabled: usize = enabled.values().map(BTreeSet::len).sum();
        let after_activated: usize = activated.values().map(BTreeSet::len).sum();
        if after_enabled == before_enabled && after_activated == before_activated {
            break;
        }

        for (key, features) in &enabled {
            for feature in features {
                queue.push_back((key.clone(), feature.clone()));
            }
        }
    }

    Ok((enabled, activated))
}

/// Whether `feature` is the implicit feature of an optional dependency.
///
/// Cargo gives every optional dependency an implicit feature named like the
/// dependency, unless some feature entry links it without a feature via
/// `dep:<name>` (which suppresses the implicit feature).
fn implicit_feature(package: &Package, feature: &str) -> bool {
    let is_optional = package
        .dependencies
        .iter()
        .any(|dependency| dependency.name == feature && dependency.optional);
    let suppressed = package
        .features
        .values()
        .flatten()
        .any(|entry| entry.strip_prefix("dep:").is_some_and(|dep| dep == feature));

    is_optional && !suppressed
}

/// Whether the optional dependency `name` is active for `package` per Cargo's
/// weak-feature rules: it must be either non-optional, activated by a
/// `dep:<name>` shortcut, or enabled through its implicit feature.
fn is_dep_active(
    package: &Package,
    enabled: &BTreeMap<PackageKey, BTreeSet<String>>,
    activated: &BTreeMap<PackageKey, BTreeSet<String>>,
    package_key: &PackageKey,
    name: &str,
) -> bool {
    let declared_active = package
        .dependencies
        .iter()
        .any(|dependency| dependency.name == name && !dependency.optional);
    declared_active
        || enabled
            .get(package_key)
            .is_some_and(|features| features.contains(name))
        || activated
            .get(package_key)
            .is_some_and(|deps| deps.contains(name))
}

/// Quotes a feature name for `--cfg feature="..."`.
pub(crate) fn quote_cfg(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Splits user rustflags, preferring Cargo's encoded form.
///
/// `CARGO_ENCODED_RUSTFLAGS` separates flags with the unit separator (0x1f),
/// while `RUSTFLAGS` is split on whitespace.
pub(crate) fn rustflags(encoded: Option<&str>, plain: Option<&str>) -> Vec<String> {
    if let Some(encoded) = encoded {
        return encoded
            .split('\u{1f}')
            .filter(|flag| !flag.is_empty())
            .map(ToOwned::to_owned)
            .collect();
    }

    plain
        .map(|flags| flags.split_whitespace().map(ToOwned::to_owned).collect())
        .unwrap_or_default()
}

/// Version of a package as a string, or an empty string when unresolved.
pub(crate) fn package_version(key: &PackageKey) -> String {
    key.version
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default()
}

/// One numeric component of a package version (0 = major, 1 = minor,
/// 2 = patch), matching Cargo's `CARGO_PKG_VERSION_*` variables. Pre-release
/// suffixes are excluded; see [`version_pre`].
pub(crate) fn version_part(key: &PackageKey, index: usize) -> String {
    let Some(version) = &key.version else {
        return "0".to_owned();
    };
    let part = match index {
        0 => version.major,
        1 => version.minor,
        _ => version.patch,
    };
    part.to_string()
}

/// The pre-release component of a package version (Cargo's
/// `CARGO_PKG_VERSION_PRE`), empty for stable versions.
pub(crate) fn version_pre(key: &PackageKey) -> String {
    key.version
        .as_ref()
        .map_or_else(String::new, |version| version.pre.to_string())
}

/// Deterministic stamp distinguishing versions of the same crate in paths.
fn version_stamp(key: &PackageKey) -> String {
    key.version.as_ref().map_or_else(
        || "0".to_owned(),
        |version| version.to_string().replace('.', "_"),
    )
}

/// Deterministic output path of a test harness executable.
///
/// Test binaries live in `target/<profile>/deps/<crate>-<version><EXE_SUFFIX>`
/// like Cargo's `deps` test binaries. Names that would collide (a lib unit
/// test and an integration test of the same crate) get a numeric suffix.
fn test_output_path(
    deps_dir: &Path,
    crate_name: &str,
    key: &PackageKey,
    used_names: &mut BTreeSet<String>,
) -> PathBuf {
    let mut name = format!("{}-{}", crate_name, version_stamp(key));
    let mut counter = 1usize;
    while !used_names.insert(name.clone()) {
        counter += 1;
        name = format!("{}-{}-{}", crate_name, version_stamp(key), counter);
    }
    deps_dir.join(format!("{name}{EXE_SUFFIX}"))
}

/// Packages that must be fully built even when only type-checking.
///
/// Only proc-macros, build-dependencies, and their transitive dependencies
/// need real artifacts during `check`. Packages that merely own a `build.rs`
/// can stay metadata-only for their library/binary targets; their build script
/// unit itself is always compiled and executed as a binary.
fn full_build_set(
    packages: &BTreeMap<PackageKey, Package>,
    resolution: &Resolution,
) -> BTreeSet<PackageKey> {
    let mut full: BTreeSet<PackageKey> = BTreeSet::new();

    for (key, package) in packages {
        if package
            .targets
            .iter()
            .any(|target| target.kind == TargetKind::ProcMacro)
        {
            full.insert(key.clone());
        }

        if let Some(resolved) = resolution.packages.get(key) {
            for (dependency, kinds) in &resolved.dependency_kinds {
                if kinds.contains(&DependencyKind::Build) && packages.contains_key(dependency) {
                    full.insert(dependency.clone());
                }
            }
        }
    }

    let mut queue: Vec<PackageKey> = full.iter().cloned().collect();
    while let Some(key) = queue.pop() {
        let dependencies = resolution
            .packages
            .get(&key)
            .into_iter()
            .flat_map(|package| package.dependencies.iter().cloned());

        for dependency in dependencies {
            if packages.contains_key(&dependency) && full.insert(dependency.clone()) {
                queue.push(dependency);
            }
        }
    }

    full
}

/// Orders packages so every package comes after its dependencies using Kahn's
/// algorithm in O(V + E) time.
/// Maps feature-activated optional dependency names to resolved package keys.
///
/// The resolver does not expand registry packages' features, so `dep:`
/// activations are computed by the engine. `topological_order` needs the
/// resulting edges so units are ordered after the optional dependencies their
/// features link.
///
/// Activation honors the dependency's target gate: a `cfg(unix)`-only optional
/// dependency pulled in by a feature (e.g. tokio's `signal` feature listing
/// `signal-hook-registry`) is not linked on other platforms, so it earns no
/// edge — mirroring `unit_dependencies`, which drops the same declarations.
fn activated_edges(
    packages: &BTreeMap<PackageKey, Package>,
    resolution: &Resolution,
    activated: &BTreeMap<PackageKey, BTreeSet<String>>,
    platform: &Platform,
) -> Result<BTreeMap<PackageKey, Vec<PackageKey>>, BuildError> {
    let mut edges: BTreeMap<PackageKey, Vec<PackageKey>> = BTreeMap::new();
    let host = Platform::host();

    for (key, names) in activated {
        let Some(package) = packages.get(key) else {
            continue;
        };

        for name in names {
            let Some(declaration) = package
                .dependencies
                .iter()
                .find(|dependency| dependency.name == *name)
            else {
                continue;
            };

            if let Some(target) = declaration.target.as_deref() {
                let applicable = if declaration.kind == DependencyKind::Build {
                    &host
                } else {
                    platform
                };

                if !applicable.applies(target)? {
                    continue;
                }
            }

            let requirement = match &declaration.source {
                DependencySource::Registry { req, .. } => Some(req),
                DependencySource::Path { .. } | DependencySource::Git { .. } => None,
            };

            if let Some(dependency_key) =
                pick_dependency_key(declaration.package_name(), requirement, resolution)
            {
                edges.entry(key.clone()).or_default().push(dependency_key);
            }
        }
    }

    Ok(edges)
}

/// Picks the best matching resolved package for a dependency name and
/// requirement, preferring the highest version.
fn pick_dependency_key(
    name: &str,
    requirement: Option<&semver::VersionReq>,
    resolution: &Resolution,
) -> Option<PackageKey> {
    resolution
        .packages
        .keys()
        .filter(|candidate| candidate.name == name)
        .filter(|candidate| match requirement {
            Some(req) => candidate
                .version
                .as_ref()
                .is_some_and(|version| req.matches(version)),
            None => true,
        })
        .max_by(|left, right| left.version.cmp(&right.version))
        .cloned()
}

fn topological_order(
    packages: &BTreeMap<PackageKey, Package>,
    resolution: &Resolution,
    extra_edges: &BTreeMap<PackageKey, Vec<PackageKey>>,
) -> Result<Vec<PackageKey>, BuildError> {
    let mut in_degree: BTreeMap<PackageKey, usize> =
        packages.keys().map(|key| (key.clone(), 0usize)).collect();
    let mut dependents: BTreeMap<PackageKey, Vec<PackageKey>> = BTreeMap::new();

    for key in packages.keys() {
        let mut edges: Vec<&PackageKey> = Vec::new();

        if let Some(resolved) = resolution.packages.get(key) {
            edges.extend(resolved.dependencies.iter());
        }
        if let Some(extra) = extra_edges.get(key) {
            edges.extend(extra.iter());
        }

        for dependency in edges {
            if !packages.contains_key(dependency) || dependency == key {
                continue;
            }
            *in_degree.entry(key.clone()).or_default() += 1;
            dependents
                .entry(dependency.clone())
                .or_default()
                .push(key.clone());
        }
    }

    let mut queue: VecDeque<PackageKey> = in_degree
        .iter()
        .filter(|&(_, &degree)| degree == 0)
        .map(|(key, _)| key.clone())
        .collect();
    let mut order = Vec::with_capacity(packages.len());

    while let Some(key) = queue.pop_front() {
        order.push(key.clone());

        if let Some(children) = dependents.get(&key) {
            for child in children {
                if let Some(degree) = in_degree.get_mut(child) {
                    *degree -= 1;
                    if *degree == 0 {
                        queue.push_back(child.clone());
                    }
                }
            }
        }
    }

    if order.len() != packages.len() {
        let package = in_degree
            .iter()
            .find(|&(_, &degree)| degree > 0)
            .map(|(key, _)| key.to_string())
            .unwrap_or_default();
        return Err(BuildError::Cycle { package });
    }

    Ok(order)
}

/// Resolves the externs a package's targets link against.
///
/// `activated` holds the optional dependency names that an enabled feature
/// activates through `dep:` entries. Those are linked even though the
/// lockfile edge set does not carry them (Cargo omits optional dependencies
/// from `Cargo.lock` unless they are activated, and the resolver does not
/// expand registry packages' features).
#[allow(clippy::too_many_arguments)] // mirrors the unit graph inputs
fn unit_dependencies(
    package: &Package,
    key: &PackageKey,
    resolution: &Resolution,
    packages: &BTreeMap<PackageKey, Package>,
    kinds: &[DependencyKind],
    platform: &Platform,
    activated: &BTreeSet<String>,
    enabled: &BTreeSet<String>,
) -> Result<Vec<UnitDependency>, BuildError> {
    let resolved = resolution
        .packages
        .get(key)
        .map(|package| package.dependencies.clone())
        .unwrap_or_default();
    let host = Platform::host();
    let mut dependencies = Vec::new();

    for declaration in package
        .dependencies
        .iter()
        .filter(|dependency| kinds.contains(&dependency.kind))
    {
        if let Some(target) = declaration.target.as_deref() {
            let applicable = if declaration.kind == DependencyKind::Build {
                &host
            } else {
                platform
            };

            if !applicable.applies(target)? {
                continue;
            }
        }

        let name = declaration.package_name();
        let requirement = match &declaration.source {
            DependencySource::Registry { req, .. } => Some(req),
            DependencySource::Path { .. } | DependencySource::Git { .. } => None,
        };

        // Optional deps must be activated by a feature to be linked.
        // `activated` holds names from `dep:` entries; `enabled` holds feature
        // names (including implicit features of optional deps).
        if declaration.optional
            && !activated.contains(&declaration.name)
            && !enabled.contains(&declaration.name)
        {
            continue;
        }

        let resolved_key = resolved
            .iter()
            .filter(|candidate| candidate.name == name)
            .find(|candidate| match (requirement, &candidate.version) {
                (Some(req), Some(version)) => req.matches(version),
                _ => true,
            })
            .cloned()
            .or_else(|| {
                // Feature-activated optional dependency: pick the best
                // matching resolved node by name and requirement.
                (declaration.optional && activated.contains(&declaration.name))
                    .then(|| pick_dependency_key(name, requirement, resolution))
                    .flatten()
            });

        let Some(resolved_key) = resolved_key else {
            // Optional or target-specific dependencies may not be activated.
            continue;
        };

        let has_library = packages.get(&resolved_key).is_some_and(|package| {
            package
                .targets
                .iter()
                .any(|target| matches!(target.kind, TargetKind::Lib | TargetKind::ProcMacro))
        });

        if !has_library {
            return Err(BuildError::UnresolvedDependency {
                package: key.to_string(),
                dependency: name.to_owned(),
            });
        }

        dependencies.push(UnitDependency {
            extern_name: declaration.name.replace('-', "_"),
            package: resolved_key,
        });
    }

    dependencies.sort_by(|left, right| left.extern_name.cmp(&right.extern_name));
    dependencies.dedup_by(|left, right| left.extern_name == right.extern_name);

    Ok(dependencies)
}

/// Collects the packages reachable from the workspace roots through the
/// target graph: normal and dev dependencies, walking the same target- and
/// feature-filtered edges the units use. Build scripts and proc-macro crates
/// are host tools, so the walk stops at a proc-macro package instead of
/// descending into its (build-graph) dependencies.
///
/// A package that ends up in both this set and [`full_build_set`] needs two
/// compilation units: the build-override profile used for the build graph
/// differs from the target profile (notably `lto`, which decides whether the
/// rlib embeds LLVM bitcode).
///
/// A resolution with no roots (synthetic resolutions) treats every package
/// as reachable.
fn normal_graph_packages(
    packages: &BTreeMap<PackageKey, Package>,
    resolution: &Resolution,
    features: &BTreeMap<PackageKey, BTreeSet<String>>,
    activated: &BTreeMap<PackageKey, BTreeSet<String>>,
    extra_edges: &BTreeMap<PackageKey, Vec<PackageKey>>,
    platform: &Platform,
) -> Result<BTreeSet<PackageKey>, BuildError> {
    let mut reachable: BTreeSet<PackageKey> = BTreeSet::new();
    let mut queue: VecDeque<PackageKey> = if resolution.roots.is_empty() {
        resolution.packages.keys().cloned().collect()
    } else {
        resolution.roots.clone().into()
    };

    while let Some(key) = queue.pop_front() {
        if !reachable.insert(key.clone()) {
            continue;
        }
        let Some(package) = packages.get(&key) else {
            continue;
        };
        if package
            .targets
            .iter()
            .any(|target| target.kind == TargetKind::ProcMacro)
        {
            continue;
        }
        let enabled = if key.source.is_none() {
            resolution
                .packages
                .get(&key)
                .map(|resolved| resolved.features.clone())
                .unwrap_or_default()
        } else {
            features.get(&key).cloned().unwrap_or_default()
        };
        let activated_optional = activated.get(&key).cloned().unwrap_or_default();
        let deps = unit_dependencies(
            package,
            &key,
            resolution,
            packages,
            &[DependencyKind::Normal, DependencyKind::Dev],
            platform,
            &activated_optional,
            &enabled,
        )?;
        queue.extend(deps.into_iter().map(|dep| dep.package));
        if let Some(edges) = extra_edges.get(&key) {
            queue.extend(edges.iter().cloned());
        }
        if let Some(resolved) = resolution.packages.get(&key) {
            for dep in &resolved.dependencies {
                let declared = package
                    .dependencies
                    .iter()
                    .any(|declaration| dep.name == declaration.package_name());
                if !declared {
                    queue.push_back(dep.clone());
                }
            }
        }
    }

    Ok(reachable)
}

/// Collects the packages that are applicable to the current build.
///
/// The resolver records a dependency for every target, so the resolved graph
/// contains crates that never compile on this platform (unix-only helpers,
/// wasm shims, and so on). A package earns compilation units only when it is
/// reachable from a workspace root through the same target- and feature-filtered
/// edges the units use — build, normal, and dev dependencies plus
/// feature-activated optional edges. Unreachable packages are dropped from the
/// plan, mirroring Cargo's unit graph.
///
/// A resolution with no roots (synthetic resolutions) treats every package as
/// reachable so the plan still covers them.
fn applicable_packages(
    packages: &BTreeMap<PackageKey, Package>,
    resolution: &Resolution,
    features: &BTreeMap<PackageKey, BTreeSet<String>>,
    activated: &BTreeMap<PackageKey, BTreeSet<String>>,
    extra_edges: &BTreeMap<PackageKey, Vec<PackageKey>>,
    platform: &Platform,
) -> Result<BTreeSet<PackageKey>, BuildError> {
    let mut reachable: BTreeSet<PackageKey> = BTreeSet::new();
    let mut queue: VecDeque<PackageKey> = if resolution.roots.is_empty() {
        resolution.packages.keys().cloned().collect()
    } else {
        resolution.roots.clone().into()
    };

    while let Some(key) = queue.pop_front() {
        if !reachable.insert(key.clone()) {
            continue;
        }
        let Some(package) = packages.get(&key) else {
            continue;
        };

        // Mirror `BuildPlan::new`'s feature selection so the walk traverses the
        // same edges the units will.
        let enabled = if key.source.is_none() {
            resolution
                .packages
                .get(&key)
                .map(|resolved| resolved.features.clone())
                .unwrap_or_default()
        } else {
            features.get(&key).cloned().unwrap_or_default()
        };
        let activated_optional = activated.get(&key).cloned().unwrap_or_default();

        for kind in [
            DependencyKind::Build,
            DependencyKind::Normal,
            DependencyKind::Dev,
        ] {
            let deps = unit_dependencies(
                package,
                &key,
                resolution,
                packages,
                &[kind],
                platform,
                &activated_optional,
                &enabled,
            )?;
            queue.extend(deps.into_iter().map(|dep| dep.package));
        }

        if let Some(edges) = extra_edges.get(&key) {
            queue.extend(edges.iter().cloned());
        }

        // Resolution edges the manifest does not declare are invisible to
        // `unit_dependencies` (which is driven by manifest declarations). In a
        // real resolution every edge comes from a declaration — those are
        // already walked above with target and feature filtering — but a
        // resolution can still carry edges without one, so follow them to keep
        // the plan complete.
        if let Some(resolved) = resolution.packages.get(&key) {
            for dep in &resolved.dependencies {
                let declared = package
                    .dependencies
                    .iter()
                    .any(|declaration| dep.name == declaration.package_name());
                if !declared {
                    queue.push_back(dep.clone());
                }
            }
        }
    }

    Ok(reachable)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::PathBuf;

    use openbuild_manifest::{DependencyKind, Package, Target, TargetKind, Workspace};
    use openbuild_resolve::{PackageKey, Platform, Resolution, ResolvedPackage};
    use semver::Version;

    use super::{BuildPlan, CrateType, Profile, full_build_set};

    fn package(name: &str) -> Package {
        let mut package = Package::new(name, Version::new(0, 1, 0));
        package.root = PathBuf::from(name);
        package.manifest_path = PathBuf::from(name).join("Cargo.toml");

        package
    }

    fn workspace(packages: Vec<Package>) -> Workspace {
        Workspace {
            root: PathBuf::from("."),
            manifest_path: PathBuf::from("Cargo.toml"),
            resolver: openbuild_manifest::Resolver::V3,
            packages,
            default_members: Vec::new(),
            exclude: Vec::new(),
            dependencies: BTreeMap::new(),
            package: openbuild_manifest::PackageMetadata::default(),
            profiles: BTreeMap::new(),
        }
    }

    fn host() -> Platform {
        Platform::host()
    }

    #[test]
    fn rejects_unknown_package_sources() {
        let workspace = workspace(vec![package("app")]);
        let key = PackageKey {
            name: "svndep".to_owned(),
            version: Some(Version::new(1, 0, 0)),
            source: Some("svn+https://example.com/demo".to_owned()),
        };
        let resolution = Resolution {
            packages: BTreeMap::from([(key, ResolvedPackage::default())]),
            roots: Vec::new(),
        };

        let error = BuildPlan::new(&workspace, &resolution, Profile::Debug, "target", &host())
            .expect_err("unknown sources are rejected");
        assert!(error.to_string().contains("cannot be built"));
    }

    #[test]
    fn loads_git_packages_from_fetch_checkouts() {
        let dir = tempfile::tempdir().expect("temp dir");
        let url = "https://example.com/demo.git";
        let revision = "abc123";
        let checkout = dir
            .path()
            .join("git")
            .join("checkouts")
            .join(openbuild_pkg::sha256_hex(
                format!("{url}#{revision}").as_bytes(),
            ));
        let member = checkout.join("crates").join("gitdep");
        std::fs::create_dir_all(member.join("src")).expect("member dir");
        std::fs::write(
            member.join("Cargo.toml"),
            "[package]
name = \"gitdep\"
version = \"1.0.0\"
edition = \"2021\"
",
        )
        .expect("manifest");
        std::fs::write(member.join("src/lib.rs"), "").expect("source");

        let key = PackageKey {
            name: "gitdep".to_owned(),
            version: Some(Version::new(1, 0, 0)),
            source: Some(format!("git+{url}?branch=main#{revision}")),
        };
        let package =
            super::load_git_package(&key, key.source.as_deref().unwrap_or(""), dir.path())
                .expect("loads the checkout");

        assert_eq!(package.name, "gitdep");
        assert_eq!(package.root, member);
    }

    #[test]
    fn reports_missing_git_checkouts() {
        let dir = tempfile::tempdir().expect("temp dir");
        let key = PackageKey {
            name: "gitdep".to_owned(),
            version: Some(Version::new(1, 0, 0)),
            source: Some("git+https://example.com/demo.git#abc".to_owned()),
        };

        let error = super::load_git_package(&key, key.source.as_deref().unwrap_or(""), dir.path())
            .expect_err("checkout does not exist");
        assert!(error.to_string().contains("openbuild fetch"));
    }

    #[test]
    fn prefers_vendored_registry_sources() {
        use openbuild_manifest::Lockfile;

        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        let member = root.join("app");
        std::fs::create_dir_all(member.join("src")).expect("member dir");
        std::fs::write(
            member.join("Cargo.toml"),
            "[package]
name = \"app\"
version = \"0.1.0\"
edition = \"2021\"

[dependencies]
regdep = \"1.0\"
",
        )
        .expect("member manifest");
        std::fs::write(member.join("src/lib.rs"), "").expect("member source");

        let vendored = root.join("vendor").join("regdep-1.0.0");
        std::fs::create_dir_all(vendored.join("src")).expect("vendor dir");
        std::fs::write(
            vendored.join("Cargo.toml"),
            "[package]
name = \"regdep\"
version = \"1.0.0\"
edition = \"2021\"
",
        )
        .expect("vendor manifest");
        std::fs::write(vendored.join("src/lib.rs"), "").expect("vendor source");

        let lockfile = Lockfile {
            version: 4,
            packages: vec![openbuild_manifest::LockedPackage {
                name: "regdep".to_owned(),
                version: Version::new(1, 0, 0),
                source: Some("registry+https://example.com/".to_owned()),
                checksum: Some("0".repeat(64)),
                dependencies: Vec::new(),
            }],
        };
        lockfile.write(root.join("Cargo.lock")).expect("lockfile");

        let mut workspace = workspace(vec![package("app")]);
        workspace.root = root.to_path_buf();

        let key = PackageKey {
            name: "regdep".to_owned(),
            version: Some(Version::new(1, 0, 0)),
            source: Some("registry+https://example.com/".to_owned()),
        };
        let resolution = Resolution {
            packages: BTreeMap::from([(key.clone(), ResolvedPackage::default())]),
            roots: vec![PackageKey {
                name: "app".to_owned(),
                version: Some(Version::new(0, 1, 0)),
                source: None,
            }],
        };

        // The source pool is empty: only the vendored copy can satisfy the
        // dependency.
        let packages =
            super::load_packages(&workspace, &resolution, &host()).expect("vendored load");
        let package = packages
            .get(&key)
            .expect("vendored package is loaded without the pool");
        assert_eq!(package.root, vendored);
    }

    #[test]
    fn parses_rustflags() {
        assert_eq!(
            super::rustflags(None, Some("-C opt-level=1 --cfg demo")),
            ["-C", "opt-level=1", "--cfg", "demo"]
        );
        assert_eq!(
            super::rustflags(Some("-C\u{1f}opt-level=1"), Some("ignored")),
            ["-C", "opt-level=1"]
        );
        assert_eq!(super::rustflags(None, None), Vec::<String>::new());
    }

    #[test]
    fn plans_a_library_before_its_dependent() {
        let mut core = package("core");
        core.targets.push(Target {
            name: "core".to_owned(),
            kind: TargetKind::Lib,
            src_path: PathBuf::from("src/lib.rs"),
        });
        let mut app = package("app");
        app.targets.push(Target {
            name: "app".to_owned(),
            kind: TargetKind::Bin,
            src_path: PathBuf::from("src/main.rs"),
        });

        let workspace = workspace(vec![app.clone(), core.clone()]);
        let app_key = PackageKey::local(&app);
        let core_key = PackageKey::local(&core);
        let resolution = Resolution {
            packages: BTreeMap::from([
                (
                    app_key.clone(),
                    ResolvedPackage {
                        dependencies: [core_key.clone()].into(),
                        ..ResolvedPackage::default()
                    },
                ),
                (core_key.clone(), ResolvedPackage::default()),
            ]),
            roots: vec![app_key],
        };

        let plan = BuildPlan::new(&workspace, &resolution, Profile::Debug, "target", &host())
            .expect("plans");
        let kinds: Vec<(String, CrateType)> = plan
            .units()
            .iter()
            .map(|unit| (unit.crate_name.clone(), unit.crate_type))
            .collect();

        assert_eq!(
            kinds,
            [
                ("core".to_owned(), CrateType::Lib),
                ("app".to_owned(), CrateType::Bin)
            ]
        );
        assert_eq!(plan.executables().len(), 1);
    }

    #[test]
    fn plans_proc_macros_as_loadable_libraries() {
        let mut macros = package("macros");
        macros.targets.push(Target {
            name: "macros".to_owned(),
            kind: TargetKind::ProcMacro,
            src_path: PathBuf::from("src/lib.rs"),
        });

        let workspace = workspace(vec![macros.clone()]);
        let key = PackageKey::local(&macros);
        let resolution = Resolution {
            packages: BTreeMap::from([(key, ResolvedPackage::default())]),
            roots: Vec::new(),
        };

        let plan = BuildPlan::new(&workspace, &resolution, Profile::Debug, "target", &host())
            .expect("plans");
        let unit = &plan.units()[0];

        assert_eq!(unit.crate_type, CrateType::ProcMacro);
        assert_eq!(
            unit.output, None,
            "library artifacts are named deterministically during scheduling"
        );
    }

    #[test]
    fn full_build_set_excludes_normal_deps_of_build_script_packages() {
        let mut app = package("app");
        app.targets.push(Target {
            name: "build-script-build".to_owned(),
            kind: TargetKind::BuildScript,
            src_path: PathBuf::from("build.rs"),
        });
        let normal_dep = package("normal_dep");
        let build_dep = package("build_dep");

        let app_key = PackageKey::local(&app);
        let normal_key = PackageKey::local(&normal_dep);
        let build_key = PackageKey::local(&build_dep);

        let packages = BTreeMap::from([
            (app_key.clone(), app),
            (normal_key.clone(), normal_dep),
            (build_key.clone(), build_dep),
        ]);
        let resolution = Resolution {
            packages: BTreeMap::from([
                (
                    app_key,
                    ResolvedPackage {
                        dependencies: [normal_key.clone(), build_key.clone()].into(),
                        dependency_kinds: BTreeMap::from([
                            (normal_key.clone(), BTreeSet::from([DependencyKind::Normal])),
                            (build_key.clone(), BTreeSet::from([DependencyKind::Build])),
                        ]),
                        ..ResolvedPackage::default()
                    },
                ),
                (normal_key.clone(), ResolvedPackage::default()),
                (build_key.clone(), ResolvedPackage::default()),
            ]),
            roots: Vec::new(),
        };

        let full = full_build_set(&packages, &resolution);
        assert!(full.contains(&build_key));
        assert!(!full.contains(&normal_key));
    }

    #[test]
    fn compiles_dual_graph_packages_once_per_graph() {
        use openbuild_manifest::{Dependency, DependencySource};

        let declared = |kind: DependencyKind| Dependency {
            name: "shared".to_owned(),
            package: None,
            source: DependencySource::Path {
                path: PathBuf::from("../shared"),
            },
            kind,
            target: None,
            features: Vec::new(),
            default_features: true,
            optional: false,
        };

        let mut shared = package("shared");
        shared.targets.push(Target {
            name: "shared".to_owned(),
            kind: TargetKind::Lib,
            src_path: PathBuf::from("src/lib.rs"),
        });
        shared.targets.push(Target {
            name: "shared-cli".to_owned(),
            kind: TargetKind::Bin,
            src_path: PathBuf::from("src/main.rs"),
        });
        let mut app = package("app");
        app.targets.push(Target {
            name: "build-script-build".to_owned(),
            kind: TargetKind::BuildScript,
            src_path: PathBuf::from("build.rs"),
        });
        app.targets.push(Target {
            name: "app".to_owned(),
            kind: TargetKind::Bin,
            src_path: PathBuf::from("src/main.rs"),
        });
        app.dependencies.push(declared(DependencyKind::Normal));
        app.dependencies.push(declared(DependencyKind::Build));

        let workspace = workspace(vec![app.clone(), shared.clone()]);
        let app_key = PackageKey::local(&app);
        let shared_key = PackageKey::local(&shared);
        let resolution = Resolution {
            packages: BTreeMap::from([
                (
                    app_key.clone(),
                    ResolvedPackage {
                        dependencies: [shared_key.clone()].into(),
                        dependency_kinds: BTreeMap::from([(
                            shared_key.clone(),
                            BTreeSet::from([DependencyKind::Normal, DependencyKind::Build]),
                        )]),
                        ..ResolvedPackage::default()
                    },
                ),
                (shared_key, ResolvedPackage::default()),
            ]),
            roots: vec![app_key],
        };

        let plan = BuildPlan::new(&workspace, &resolution, Profile::Release, "target", &host())
            .expect("plans");
        let contexts: Vec<(String, bool)> = plan
            .units()
            .iter()
            .filter(|unit| unit.crate_type == CrateType::Lib)
            .map(|unit| (unit.crate_name.clone(), unit.in_build_graph))
            .collect();

        assert_eq!(
            contexts,
            [("shared".to_owned(), false), ("shared".to_owned(), true)],
            "a package needed by both graphs gets a target unit and a build-override unit"
        );
        let bins: Vec<String> = plan
            .units()
            .iter()
            .filter(|unit| unit.crate_type == CrateType::Bin)
            .map(|unit| unit.crate_name.clone())
            .collect();
        assert_eq!(
            bins,
            ["app"],
            "only workspace members contribute binaries, not dependency packages"
        );
    }

    #[test]
    fn target_lock_is_exclusive_and_released_on_drop() {
        let dir = tempfile::tempdir().expect("temp dir");
        let lock = super::TargetLock::acquire(dir.path()).expect("lock");

        let second = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.path().join(super::TARGET_LOCK_FILE))
            .expect("lock file");
        assert!(
            second.try_lock().is_err(),
            "a second handle must not get the lock"
        );

        drop(lock);
        assert!(second.try_lock().is_ok(), "dropping releases the lock");
    }
}
