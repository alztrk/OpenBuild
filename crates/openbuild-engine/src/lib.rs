//! Build engine for OpenBuild.
//!
//! The engine owns the unit graph and orchestrates every lower layer: it
//! loads package sources (local directories and the content-addressed pool),
//! builds a [`BuildPlan`], then drives `rustc` for each unit in dependency
//! order, runs `build.rs` scripts and links the final executables. It depends
//! on every crate below it and must never be depended on by them.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;

use openbuild_buildscript::{BuildScriptOutput, parse_output};
use openbuild_manifest::{
    DependencyKind, DependencySource, Edition, Package, TargetKind, Workspace,
};
use openbuild_pkg::{PkgConfig, SourcePool};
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
enum BuildMode {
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
    /// Features enabled for the package, passed as `--cfg feature="..."`.
    pub features: BTreeSet<String>,
    /// Libraries this unit links against.
    pub dependencies: Vec<UnitDependency>,
    /// Final artifact, when it is known in advance (binaries and build
    /// scripts). Library artifacts are discovered after compilation because
    /// `rustc` names them with a content hash.
    pub output: Option<PathBuf>,
}

/// Outcome of a build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildReport {
    /// Number of units compiled.
    pub compiled: usize,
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

/// An ordered set of compilation units.
#[derive(Debug, Clone)]
pub struct BuildPlan {
    units: Vec<Unit>,
    full_build: BTreeSet<PackageKey>,
    profile: Profile,
    target_dir: PathBuf,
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
        let features = feature_sets(&packages, resolution);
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
                    features: enabled.clone(),
                    dependencies,
                    output: Some(output),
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
                    features: enabled.clone(),
                    dependencies,
                    output: None,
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
                    features: enabled.clone(),
                    dependencies,
                    output: Some(bin_dir.join(format!("{}{}", bin.name, EXE_SUFFIX))),
                });
            }
        }

        Ok(Self {
            units,
            full_build: full_build_set(&packages, resolution),
            profile,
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

    /// Compiles every unit in order.
    ///
    /// # Errors
    ///
    /// Returns the compiler diagnostics of the first unit that fails.
    pub fn build(&self, toolchain: &Toolchain) -> Result<BuildReport, BuildError> {
        self.compile_all(toolchain, BuildMode::Build)
    }

    /// Type-checks every unit, emitting metadata only (like `cargo check`).
    ///
    /// Build scripts are still compiled and run, because their output affects
    /// the metadata of their package.
    ///
    /// # Errors
    ///
    /// Returns the compiler diagnostics of the first unit that fails.
    pub fn check(&self, toolchain: &Toolchain) -> Result<BuildReport, BuildError> {
        self.compile_all(toolchain, BuildMode::Check)
    }

    fn compile_all(
        &self,
        toolchain: &Toolchain,
        mode: BuildMode,
    ) -> Result<BuildReport, BuildError> {
        let deps_dir = self.target_dir.join(self.profile.directory()).join("deps");
        std::fs::create_dir_all(&deps_dir).map_err(|source| BuildError::Io {
            path: deps_dir.clone(),
            source,
        })?;

        let mut script_outputs: BTreeMap<PackageKey, BuildScriptOutput> = BTreeMap::new();
        let mut libraries: BTreeMap<PackageKey, PathBuf> = BTreeMap::new();

        for unit in &self.units {
            let artifact = if unit.crate_type == CrateType::BuildScript {
                self.compile(unit, toolchain, &deps_dir, &libraries, None, None, mode)?;
                let output = self.run_build_script(unit, toolchain)?;
                script_outputs.insert(unit.package.clone(), output);
                None
            } else {
                let has_script = script_outputs.contains_key(&unit.package);
                let out_dir = has_script.then(|| self.build_out_dir(&unit.package));
                self.compile(
                    unit,
                    toolchain,
                    &deps_dir,
                    &libraries,
                    script_outputs.get(&unit.package),
                    out_dir.as_deref(),
                    mode,
                )?
            };

            if let Some(artifact) = artifact {
                libraries.insert(unit.package.clone(), artifact);
            }
        }

        Ok(BuildReport {
            compiled: self.units.len(),
        })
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

    #[allow(clippy::too_many_lines, clippy::too_many_arguments)] // one rustc invocation, kept together for readability
    fn compile(
        &self,
        unit: &Unit,
        toolchain: &Toolchain,
        deps_dir: &Path,
        libraries: &BTreeMap<PackageKey, PathBuf>,
        script: Option<&BuildScriptOutput>,
        out_dir: Option<&Path>,
        mode: BuildMode,
    ) -> Result<Option<PathBuf>, BuildError> {
        // Build scripts run as real binaries and proc-macros are loaded by
        // their dependents, so they and their dependencies are fully built
        // even during `check`.
        let mode = if self.full_build.contains(&unit.package) {
            BuildMode::Build
        } else {
            mode
        };
        if let Some(parent) = unit.output.as_deref().and_then(Path::parent) {
            std::fs::create_dir_all(parent).map_err(|source| BuildError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }

        let is_library = matches!(unit.crate_type, CrateType::Lib | CrateType::ProcMacro);
        let uses_staging = is_library || mode == BuildMode::Check;
        let staging = if uses_staging {
            let staging = self.staging_dir(unit);
            if staging.exists() {
                let _ = std::fs::remove_dir_all(&staging);
            }
            std::fs::create_dir_all(&staging).map_err(|source| BuildError::Io {
                path: staging.clone(),
                source,
            })?;

            Some(staging)
        } else {
            None
        };

        let mut command = Command::new(toolchain.rustc());
        command
            .arg("--crate-name")
            .arg(&unit.crate_name)
            .arg("--edition")
            .arg(unit.edition.as_str())
            .arg(&unit.src_path)
            .arg("--crate-type")
            .arg(match unit.crate_type {
                CrateType::Lib => "lib",
                CrateType::ProcMacro => "proc-macro",
                CrateType::Bin | CrateType::BuildScript => "bin",
            })
            .arg("-C")
            .arg(format!("metadata={}", version_stamp(&unit.package)))
            .arg("-L")
            .arg(format!("dependency={}", deps_dir.display()))
            .env("CARGO_MANIFEST_DIR", &unit.package_root)
            .env("CARGO_PKG_NAME", &unit.package.name)
            .env("CARGO_PKG_VERSION", package_version(&unit.package))
            .env("CARGO_PKG_VERSION_MAJOR", version_part(&unit.package, 0))
            .env("CARGO_PKG_VERSION_MINOR", version_part(&unit.package, 1))
            .env("CARGO_PKG_VERSION_PATCH", version_part(&unit.package, 2));

        if mode == BuildMode::Check {
            command.arg("--emit=metadata");
        }

        if let Some(staging) = &staging {
            // Let rustc name the artifact with its content hash; it is moved
            // into `deps_dir` afterwards so transitive dependencies can be
            // found by hash.
            command.arg("--out-dir").arg(staging);
        } else if let Some(output) = &unit.output {
            command.arg("-o").arg(output);
        }

        if unit.crate_type == CrateType::ProcMacro {
            // rustc does not implicitly link `proc_macro` into proc-macro
            // crates; Cargo passes it explicitly and so do we.
            command.arg("--extern").arg("proc_macro");
        }

        match self.profile {
            Profile::Debug => {
                command.arg("-C").arg("debuginfo=2");
            }
            Profile::Release => {
                command.arg("-C").arg("opt-level=3");
            }
        }

        for flag in rustflags(
            std::env::var("CARGO_ENCODED_RUSTFLAGS").ok().as_deref(),
            std::env::var("RUSTFLAGS").ok().as_deref(),
        ) {
            command.arg(flag);
        }

        for feature in &unit.features {
            command
                .arg("--cfg")
                .arg(format!("feature={}", quote_cfg(feature)));
        }

        for dependency in &unit.dependencies {
            let Some(path) = libraries.get(&dependency.package) else {
                return Err(BuildError::UnresolvedDependency {
                    package: unit.package.to_string(),
                    dependency: dependency.extern_name.clone(),
                });
            };

            command
                .arg("--extern")
                .arg(format!("{}={}", dependency.extern_name, path.display()));
        }

        if let Some(out_dir) = out_dir {
            command.env("OUT_DIR", out_dir);
        }

        if let Some(script) = script {
            for cfg in &script.cfgs {
                command.arg("--cfg").arg(cfg);
            }
            for check in &script.check_cfgs {
                command.arg("--check-cfg").arg(check);
            }
            for (name, value) in &script.env {
                command.env(name, value);
            }
            for library in &script.link_libs {
                command.arg("-l").arg(library);
            }
            for search in &script.link_search {
                command.arg("-L").arg(search);
            }
        }

        let output = command.output().map_err(|source| BuildError::Spawn {
            command: format!("{} {}", toolchain.rustc().display(), unit.crate_name),
            source,
        })?;

        if !output.status.success() {
            return Err(BuildError::Compile {
                crate_name: unit.crate_name.clone(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }

        let Some(staging) = staging else {
            return Ok(None);
        };

        if !is_library {
            let _ = std::fs::remove_dir_all(&staging);
            return Ok(None);
        }

        let mut produced: Vec<PathBuf> = std::fs::read_dir(&staging)
            .map_err(|source| BuildError::Io {
                path: staging.clone(),
                source,
            })?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| is_library_artifact(path, mode))
            .collect();
        produced.sort();

        let Some(artifact) = produced.first() else {
            let _ = std::fs::remove_dir_all(&staging);

            return Err(BuildError::MissingArtifact {
                crate_name: unit.crate_name.clone(),
            });
        };

        let file_name = artifact
            .file_name()
            .ok_or_else(|| BuildError::MissingArtifact {
                crate_name: unit.crate_name.clone(),
            })?;
        let destination = deps_dir.join(file_name);

        if destination.exists() {
            std::fs::remove_file(&destination).map_err(|source| BuildError::Io {
                path: destination.clone(),
                source,
            })?;
        }

        std::fs::rename(artifact, &destination).map_err(|source| BuildError::Io {
            path: destination.clone(),
            source,
        })?;
        let _ = std::fs::remove_dir_all(&staging);

        Ok(Some(destination))
    }

    /// Directory rustc writes a library into before it is moved to `deps`.
    fn staging_dir(&self, unit: &Unit) -> PathBuf {
        self.target_dir
            .join(self.profile.directory())
            .join("staging")
            .join(format!(
                "{}-{}",
                unit.crate_name,
                version_stamp(&unit.package)
            ))
    }

    /// Directory `OUT_DIR` points to for packages with a build script.
    fn build_out_dir(&self, key: &PackageKey) -> PathBuf {
        self.target_dir
            .join(self.profile.directory())
            .join("build")
            .join(format!("{}-{}", key.name, version_stamp(key)))
            .join("out")
    }

    /// Runs a compiled build script and parses its directives.
    fn run_build_script(
        &self,
        unit: &Unit,
        toolchain: &Toolchain,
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
        let version = unit
            .package
            .version
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        let mut parts = version.split('.');
        let major = parts.next().unwrap_or("0").to_owned();
        let minor = parts.next().unwrap_or("0").to_owned();
        let patch = parts.next().unwrap_or("0").to_owned();
        let profile = self.profile.directory();
        let release = self.profile == Profile::Release;

        let mut command = Command::new(executable);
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
            .env(
                "NUM_JOBS",
                std::thread::available_parallelism()
                    .map_or(4, std::num::NonZero::get)
                    .to_string(),
            );

        for (name, value) in target_env(toolchain.host()) {
            command.env(name, value);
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

    let registry_keys: Vec<&PackageKey> = resolution
        .packages
        .keys()
        .filter(|key| key.source.is_some())
        .collect();

    if registry_keys.is_empty() {
        return Ok(packages);
    }

    for key in &registry_keys {
        if key
            .source
            .as_deref()
            .is_some_and(|source| source.starts_with("git+"))
        {
            return Err(BuildError::UnsupportedSource {
                package: key.to_string(),
            });
        }
    }

    let config = PkgConfig::from_env();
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

/// Feature names enabled for every package, following the manifest feature
/// tables and dependency declarations.
///
/// This fills the gap left by the version resolver: registry packages have no
/// per-package feature set in the resolution yet, so the engine unifies them
/// here before passing `--cfg feature="..."` to `rustc`.
fn feature_sets(
    packages: &BTreeMap<PackageKey, Package>,
    resolution: &Resolution,
) -> BTreeMap<PackageKey, BTreeSet<String>> {
    let mut enabled: BTreeMap<PackageKey, BTreeSet<String>> = BTreeMap::new();
    let mut queue: VecDeque<(PackageKey, String)> = VecDeque::new();

    // Default features are enabled for every package. A declaration-level
    // `default-features = false` is not modeled yet.
    for key in packages.keys() {
        queue.push_back((key.clone(), "default".to_owned()));
    }

    // Features requested by dependency declarations.
    for (key, resolved) in &resolution.packages {
        let Some(package) = packages.get(key) else {
            continue;
        };

        for declaration in &package.dependencies {
            if declaration.features.is_empty() {
                continue;
            }

            let Some(dependency) = resolved
                .dependencies
                .iter()
                .find(|candidate| candidate.name == declaration.package_name())
            else {
                continue;
            };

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

    enabled
}

/// Quotes a feature name for `--cfg feature="..."`.
fn quote_cfg(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Whether `path` is a loadable library artifact for `mode`.
fn is_library_artifact(path: &Path, mode: BuildMode) -> bool {
    path.extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|extension| match mode {
            BuildMode::Build => matches!(extension, "rlib" | "dll" | "so" | "dylib"),
            BuildMode::Check => extension == "rmeta",
        })
}

/// `CARGO_CFG_*` variables derived from a target triple.
fn target_env(triple: &str) -> Vec<(&'static str, String)> {
    let arch = triple.split('-').next().unwrap_or_default();
    let os = if triple.contains("windows") {
        "windows"
    } else if triple.contains("linux") {
        "linux"
    } else if triple.contains("darwin") {
        "macos"
    } else if triple.contains("android") {
        "android"
    } else if triple.contains("ios") {
        "ios"
    } else {
        "unknown"
    };
    let family = if os == "windows" { "windows" } else { "unix" };
    let env = if triple.ends_with("-msvc") {
        "msvc"
    } else if triple.contains("gnu") {
        "gnu"
    } else {
        ""
    };

    vec![
        ("CARGO_CFG_TARGET_ARCH", arch.to_owned()),
        ("CARGO_CFG_TARGET_OS", os.to_owned()),
        ("CARGO_CFG_TARGET_FAMILY", family.to_owned()),
        ("CARGO_CFG_TARGET_ENV", env.to_owned()),
        (
            "CARGO_CFG_TARGET_POINTER_WIDTH",
            if arch.contains("64") { "64" } else { "32" }.to_owned(),
        ),
    ]
}

/// Splits user rustflags, preferring Cargo's encoded form.
///
/// `CARGO_ENCODED_RUSTFLAGS` separates flags with the unit separator (0x1f),
/// while `RUSTFLAGS` is split on whitespace.
fn rustflags(encoded: Option<&str>, plain: Option<&str>) -> Vec<String> {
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
fn package_version(key: &PackageKey) -> String {
    key.version
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default()
}

/// One numeric component of a package version.
fn version_part(key: &PackageKey, index: usize) -> String {
    package_version(key)
        .split('.')
        .nth(index)
        .unwrap_or("0")
        .to_owned()
}

/// Deterministic stamp distinguishing versions of the same crate.
fn version_stamp(key: &PackageKey) -> String {
    key.version.as_ref().map_or_else(
        || "0".to_owned(),
        |version| version.to_string().replace('.', "_"),
    )
}

/// Packages that must be fully built even when only type-checking.
///
/// Build scripts are executed and proc-macros are loaded by their dependents,
/// which requires real artifacts and MIR for everything they link against.
fn full_build_set(
    packages: &BTreeMap<PackageKey, Package>,
    resolution: &Resolution,
) -> BTreeSet<PackageKey> {
    let mut full: BTreeSet<PackageKey> = packages
        .iter()
        .filter(|(_, package)| {
            package.targets.iter().any(|target| {
                matches!(target.kind, TargetKind::BuildScript | TargetKind::ProcMacro)
            })
        })
        .map(|(key, _)| key.clone())
        .collect();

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

/// Orders packages so every package comes after its dependencies.
fn topological_order(
    packages: &BTreeMap<PackageKey, Package>,
    resolution: &Resolution,
) -> Result<Vec<PackageKey>, BuildError> {
    let mut remaining: BTreeMap<PackageKey, BTreeSet<PackageKey>> = packages
        .keys()
        .map(|key| {
            let dependencies = resolution
                .packages
                .get(key)
                .map(|package| {
                    package
                        .dependencies
                        .iter()
                        .filter(|dependency| packages.contains_key(*dependency))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();

            (key.clone(), dependencies)
        })
        .collect();

    let mut order = Vec::with_capacity(remaining.len());

    while !remaining.is_empty() {
        let ready: Vec<PackageKey> = remaining
            .iter()
            .filter(|(_, dependencies)| dependencies.is_empty())
            .map(|(key, _)| key.clone())
            .collect();

        if ready.is_empty() {
            let package = remaining
                .keys()
                .next()
                .map(ToString::to_string)
                .unwrap_or_default();
            return Err(BuildError::Cycle { package });
        }

        for key in &ready {
            remaining.remove(key);
        }
        for dependencies in remaining.values_mut() {
            for key in &ready {
                dependencies.remove(key);
            }
        }
        order.extend(ready);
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
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use openbuild_manifest::{Package, Workspace};
    use openbuild_resolve::{PackageKey, Platform, Resolution, ResolvedPackage};
    use semver::Version;

    use super::{BuildPlan, CrateType, Profile};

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
    fn rejects_git_packages() {
        let workspace = workspace(vec![package("app")]);
        let key = PackageKey {
            name: "gitdep".to_owned(),
            version: Some(Version::new(1, 0, 0)),
            source: Some("git+https://example.com/demo.git#abc".to_owned()),
        };
        let resolution = Resolution {
            packages: BTreeMap::from([(key, ResolvedPackage::default())]),
            roots: Vec::new(),
        };

        let error = BuildPlan::new(&workspace, &resolution, Profile::Debug, "target", &host())
            .expect_err("git sources are not supported");
        assert!(error.to_string().contains("Git packages"));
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
        core.targets.push(openbuild_manifest::Target {
            name: "core".to_owned(),
            kind: openbuild_manifest::TargetKind::Lib,
            src_path: PathBuf::from("src/lib.rs"),
        });
        let mut app = package("app");
        app.targets.push(openbuild_manifest::Target {
            name: "app".to_owned(),
            kind: openbuild_manifest::TargetKind::Bin,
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
        macros.targets.push(openbuild_manifest::Target {
            name: "macros".to_owned(),
            kind: openbuild_manifest::TargetKind::ProcMacro,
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
            "library artifacts are named by rustc after compilation"
        );
    }
}
