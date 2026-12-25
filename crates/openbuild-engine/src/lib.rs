//! Build engine for OpenBuild.
//!
//! The engine owns the unit graph and orchestrates every lower layer: it
//! loads package sources (local directories and the content-addressed pool),
//! builds a [`BuildPlan`], then drives `rustc` in parallel with pipelining,
//! fingerprint skipping, `build.rs` execution and `jobserver` coordination.
//! It depends on every crate below it and must never be depended on by them.

mod fingerprint;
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
        load_packages(self.workspace, self.resolution)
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
    pub(crate) full_build: BTreeSet<PackageKey>,
    pub(crate) profile: Profile,
    pub(crate) profiles: BTreeMap<String, ManifestProfile>,
    pub(crate) target_dir: PathBuf,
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
        let packages = load_packages(workspace, resolution)?;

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

        let order = topological_order(&packages, resolution)?;
        let features = feature_sets(&packages, resolution, platform)?;
        let bin_dir = target_dir.join(profile.directory());
        let mut units = Vec::new();

        for key in &order {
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
                )?;
                let linked_dependencies: Vec<PackageKey> = unit_dependencies(
                    package,
                    key,
                    resolution,
                    &packages,
                    &[DependencyKind::Normal],
                    platform,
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
                )?;

                units.push(Unit {
                    package: key.clone(),
                    crate_name,
                    crate_type,
                    edition: package.edition,
                    src_path: package.root.join(&lib.src_path),
                    package_root: package.root.clone(),
                    links: package.links.clone(),
                    features: enabled.clone(),
                    dependencies,
                    linked_dependencies: Vec::new(),
                    output: None,
                    is_proc_macro_source: crate_type == CrateType::ProcMacro,
                });
            }

            for bin in package
                .targets
                .iter()
                .filter(|target| target.kind == TargetKind::Bin)
            {
                let crate_name = bin.name.replace('-', "_");
                let mut dependencies = unit_dependencies(
                    package,
                    key,
                    resolution,
                    &packages,
                    &[DependencyKind::Normal],
                    platform,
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
                });
            }
        }

        let full_build = full_build_set(&packages, resolution);

        Ok(Self {
            units,
            full_build,
            profile,
            profiles: workspace.profiles.clone(),
            target_dir,
        })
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
        let packages = load_packages(workspace, resolution)?;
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
        scheduler::execute_plan(self, toolchain, BuildMode::Build, jobs)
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
        scheduler::execute_plan(self, toolchain, BuildMode::Check, jobs)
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
            .env("TARGET", toolchain.host())
            .env("HOST", toolchain.host())
            .env("PROFILE", profile)
            .env("OPT_LEVEL", if release { "3" } else { "0" })
            .env("DEBUG", if release { "false" } else { "true" })
            .env("RUSTC", toolchain.rustc())
            .env("NUM_JOBS", default_jobs().to_string());

        for (name, value) in toolchain.cargo_cfg_env() {
            command.env(name, value);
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
) -> Result<BTreeMap<PackageKey, Package>, BuildError> {
    let mut packages: BTreeMap<PackageKey, Package> = workspace_packages(workspace)?
        .into_iter()
        .map(|package| (PackageKey::local(&package), package))
        .collect();

    let config = PkgConfig::from_env();
    let mut registry_keys: Vec<&PackageKey> = Vec::new();

    for key in resolution
        .packages
        .keys()
        .filter(|key| key.source.is_some())
    {
        let source = key.source.as_deref().unwrap_or_default();
        if source.starts_with("git+") {
            packages.insert(key.clone(), load_git_package(key, source, &config.home)?);
        } else if source.starts_with("registry+") {
            registry_keys.push(key);
        } else {
            return Err(BuildError::UnsupportedSource {
                package: key.to_string(),
            });
        }
    }

    if registry_keys.is_empty() {
        return Ok(packages);
    }

    let pool = SourcePool::new(config.source_pool())?;
    let lockfile = workspace
        .load_lockfile()?
        .ok_or_else(|| BuildError::MissingSource {
            package: registry_keys
                .first()
                .map(ToString::to_string)
                .unwrap_or_default(),
            pool: config.source_pool(),
        })?;

    for key in registry_keys {
        let Some(version) = &key.version else {
            return Err(BuildError::UnsupportedSource {
                package: key.to_string(),
            });
        };

        let locked = lockfile.package(&key.name, Some(version)).ok_or_else(|| {
            BuildError::MissingSource {
                package: key.to_string(),
                pool: config.source_pool(),
            }
        })?;
        let checksum = locked
            .checksum
            .as_deref()
            .ok_or_else(|| BuildError::MissingChecksum {
                package: key.to_string(),
            })?;
        let directory = pool
            .lookup(checksum)
            .ok_or_else(|| BuildError::MissingSource {
                package: key.to_string(),
                pool: config.source_pool(),
            })?;
        let package = openbuild_manifest::load_package(&directory)?;

        packages.insert(key.clone(), package);
    }

    Ok(packages)
}

/// Loads a Git package from the checkout `openbuild fetch` materialized.
///
/// Checkouts live under `<home>/git/checkouts/<sha256 of "url#rev">`; a
/// checkout can hold a whole repository, so the package is located by name.
fn load_git_package(key: &PackageKey, source: &str, home: &Path) -> Result<Package, BuildError> {
    let (url, revision) =
        split_git_source(source).ok_or_else(|| BuildError::UnsupportedSource {
            package: key.to_string(),
        })?;
    let checkout = home
        .join("git")
        .join("checkouts")
        .join(sha256_hex(format!("{url}#{revision}").as_bytes()));

    if !checkout.is_dir() {
        return Err(BuildError::MissingSource {
            package: key.to_string(),
            pool: checkout,
        });
    }

    find_package(&checkout, &key.name)?.ok_or_else(|| BuildError::MissingSource {
        package: key.to_string(),
        pool: checkout,
    })
}

/// Splits a lockfile Git source (`git+URL?branch=x#rev`) into URL and revision.
fn split_git_source(source: &str) -> Option<(String, String)> {
    let rest = source.strip_prefix("git+")?;
    let (url, revision) = rest.split_once('#')?;
    let url = url.split('?').next().unwrap_or(url);

    Some((url.to_owned(), revision.to_owned()))
}

/// Finds the package named `name` anywhere in a Git checkout.
fn find_package(root: &Path, name: &str) -> Result<Option<Package>, BuildError> {
    let mut queue = vec![root.to_path_buf()];

    while let Some(directory) = queue.pop() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&directory)
            .map_err(|source| BuildError::Io {
                path: directory.clone(),
                source,
            })?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        entries.sort();

        if entries
            .iter()
            .any(|path| path.file_name().is_some_and(|file| file == "Cargo.toml"))
            && let Ok(package) = openbuild_manifest::load_package(&directory)
            && package.name == name
        {
            return Ok(Some(package));
        }

        for path in entries {
            let file_name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
            if path.is_dir() && !matches!(file_name, "target" | ".git") {
                queue.push(path);
            }
        }
    }

    Ok(None)
}

/// Feature names enabled for registry packages, respecting `default-features = false`.
///
/// Local packages already carry unified features from `openbuild-resolve`.
fn feature_sets(
    packages: &BTreeMap<PackageKey, Package>,
    resolution: &Resolution,
    platform: &Platform,
) -> Result<BTreeMap<PackageKey, BTreeSet<String>>, BuildError> {
    let mut enabled: BTreeMap<PackageKey, BTreeSet<String>> = BTreeMap::new();
    let mut queue: VecDeque<(PackageKey, String)> = VecDeque::new();
    let host = Platform::host();

    // Seed from workspace root declarations (honoring `default-features`).
    for (key, resolved) in &resolution.packages {
        let Some(package) = packages.get(key) else {
            continue;
        };

        for declaration in &package.dependencies {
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

    while let Some((package_key, feature)) = queue.pop_front() {
        if !enabled
            .entry(package_key.clone())
            .or_default()
            .insert(feature.clone())
        {
            continue;
        }

        let Some(package) = packages.get(&package_key) else {
            continue;
        };
        let Some(entries) = package.features.get(&feature) else {
            continue;
        };

        for entry in entries {
            if entry.starts_with("dep:") {
                // `dep:x` links the optional dependency without creating the
                // implicit `x` feature, so no cfg is enabled for it.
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
                    let active = resolution
                        .packages
                        .get(&package_key)
                        .is_some_and(|parent| parent.dependencies.contains(&resolved));
                    if !active {
                        continue;
                    }
                }

                queue.push_back((resolved, requested.to_owned()));
            } else {
                queue.push_back((package_key.clone(), entry.clone()));
            }
        }
    }

    Ok(enabled)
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

/// One numeric component of a package version.
pub(crate) fn version_part(key: &PackageKey, index: usize) -> String {
    package_version(key)
        .split('.')
        .nth(index)
        .unwrap_or("0")
        .to_owned()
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
fn topological_order(
    packages: &BTreeMap<PackageKey, Package>,
    resolution: &Resolution,
) -> Result<Vec<PackageKey>, BuildError> {
    let mut in_degree: BTreeMap<PackageKey, usize> =
        packages.keys().map(|key| (key.clone(), 0usize)).collect();
    let mut dependents: BTreeMap<PackageKey, Vec<PackageKey>> = BTreeMap::new();

    for key in packages.keys() {
        let Some(resolved) = resolution.packages.get(key) else {
            continue;
        };

        for dependency in &resolved.dependencies {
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
fn unit_dependencies(
    package: &Package,
    key: &PackageKey,
    resolution: &Resolution,
    packages: &BTreeMap<PackageKey, Package>,
    kinds: &[DependencyKind],
    platform: &Platform,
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

        let Some(resolved) = resolved
            .iter()
            .filter(|candidate| candidate.name == name)
            .find(|candidate| match (requirement, &candidate.version) {
                (Some(req), Some(version)) => req.matches(version),
                _ => true,
            })
        else {
            // Optional or target-specific dependencies may not be activated.
            continue;
        };

        let has_library = packages.get(resolved).is_some_and(|package| {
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
            package: resolved.clone(),
        });
    }

    dependencies.sort_by(|left, right| left.extern_name.cmp(&right.extern_name));
    dependencies.dedup_by(|left, right| left.extern_name == right.extern_name);

    Ok(dependencies)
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
