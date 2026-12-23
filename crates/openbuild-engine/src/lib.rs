//! Build engine for OpenBuild.
//!
//! The engine owns the unit graph and orchestrates every lower layer: it
//! builds a [`BuildPlan`] from the workspace and its resolution, then drives
//! `rustc` for each unit in dependency order and links the final executables.
//! It depends on every crate below it and must never be depended on by them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use openbuild_buildscript::{BuildScriptOutput, parse_output};
use openbuild_manifest::{
    DependencyKind, DependencySource, Edition, Package, TargetKind, Workspace,
};
use openbuild_resolve::{PackageKey, Resolution, ResolveError, workspace_packages};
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
    /// A package in the resolution has no local sources.
    #[error(
        "package `{package}` comes from a registry or Git source; only path and workspace packages can be built in this phase"
    )]
    UnsupportedSource {
        /// Package that cannot be built.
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

/// Kind of artifact a unit produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrateType {
    /// A Rust library, linked by dependents.
    Lib,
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
    /// Libraries this unit links against.
    pub dependencies: Vec<UnitDependency>,
    /// Artifact produced by the unit.
    pub output: PathBuf,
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
}

impl<'a> Session<'a> {
    /// Creates a session.
    #[must_use]
    pub fn new(
        workspace: &'a Workspace,
        resolution: &'a Resolution,
        toolchain: &'a Toolchain,
    ) -> Self {
        Self {
            workspace,
            resolution,
            toolchain,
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
        BuildPlan::new(self.workspace, self.resolution, profile, target_dir)
    }
}

/// An ordered set of compilation units.
#[derive(Debug, Clone)]
pub struct BuildPlan {
    units: Vec<Unit>,
    libraries: BTreeMap<PackageKey, PathBuf>,
    profile: Profile,
    target_dir: PathBuf,
}

impl BuildPlan {
    /// Plans the build of every local package in `resolution`.
    ///
    /// Units are ordered so that each one only depends on earlier units.
    ///
    /// # Errors
    ///
    /// Returns an error when the resolution contains packages without local
    /// sources, a path dependency cannot be loaded, or the local graph has a
    /// cycle.
    #[allow(clippy::too_many_lines)] // one linear pass over the unit graph, kept together for readability
    pub fn new(
        workspace: &Workspace,
        resolution: &Resolution,
        profile: Profile,
        target_dir: impl Into<PathBuf>,
    ) -> Result<Self, BuildError> {
        let packages: BTreeMap<PackageKey, Package> = workspace_packages(workspace)?
            .into_iter()
            .map(|package| (PackageKey::local(&package), package))
            .collect();

        for key in resolution.packages.keys() {
            if key.source.is_some() || key.version.is_none() || !packages.contains_key(key) {
                return Err(BuildError::UnsupportedSource {
                    package: key.to_string(),
                });
            }
        }

        let target_dir = target_dir.into();
        let order = topological_order(&packages, resolution)?;
        let deps_dir = target_dir.join(profile.directory()).join("deps");
        let mut libraries = BTreeMap::new();
        let mut units = Vec::new();

        let bin_dir = target_dir.join(profile.directory());

        for key in &order {
            let package = &packages[key];

            if let Some(script) = package
                .targets
                .iter()
                .find(|target| target.kind == TargetKind::BuildScript)
            {
                let dependencies = unit_dependencies(
                    package,
                    key,
                    resolution,
                    &libraries,
                    &[DependencyKind::Build],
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
                    dependencies,
                    output,
                });
            }

            if let Some(lib) = package
                .targets
                .iter()
                .find(|target| target.kind == TargetKind::Lib)
            {
                let crate_name = lib.name.replace('-', "_");
                let output = deps_dir.join(format!("lib{crate_name}-{}.rlib", version_stamp(key)));
                let dependencies = unit_dependencies(
                    package,
                    key,
                    resolution,
                    &libraries,
                    &[DependencyKind::Normal],
                )?;

                units.push(Unit {
                    package: key.clone(),
                    crate_name: crate_name.clone(),
                    crate_type: CrateType::Lib,
                    edition: package.edition,
                    src_path: package.root.join(&lib.src_path),
                    package_root: package.root.clone(),
                    dependencies,
                    output: output.clone(),
                });
                libraries.insert(key.clone(), output);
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
                    &libraries,
                    &[DependencyKind::Normal],
                )?;

                if let Some(lib) = package
                    .targets
                    .iter()
                    .find(|target| target.kind == TargetKind::Lib)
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
                    crate_name: crate_name.clone(),
                    crate_type: CrateType::Bin,
                    edition: package.edition,
                    src_path: package.root.join(&bin.src_path),
                    package_root: package.root.clone(),
                    dependencies,
                    output: bin_dir.join(format!("{}{}", bin.name, EXE_SUFFIX)),
                });
            }
        }

        Ok(Self {
            units,
            libraries,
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
            .map(|unit| unit.output.clone())
            .collect()
    }

    /// Compiles every unit in order.
    ///
    /// # Errors
    ///
    /// Returns the compiler diagnostics of the first unit that fails.
    pub fn build(&self, toolchain: &Toolchain) -> Result<BuildReport, BuildError> {
        let deps_dir = self.target_dir.join(self.profile.directory()).join("deps");
        std::fs::create_dir_all(&deps_dir).map_err(|source| BuildError::Io {
            path: deps_dir.clone(),
            source,
        })?;

        let mut script_outputs: BTreeMap<PackageKey, BuildScriptOutput> = BTreeMap::new();

        for unit in &self.units {
            if unit.crate_type == CrateType::BuildScript {
                self.compile(unit, toolchain, &deps_dir, None)?;
                let output = self.run_build_script(unit, toolchain)?;
                script_outputs.insert(unit.package.clone(), output);
            } else {
                self.compile(
                    unit,
                    toolchain,
                    &deps_dir,
                    script_outputs.get(&unit.package),
                )?;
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

    fn compile(
        &self,
        unit: &Unit,
        toolchain: &Toolchain,
        deps_dir: &Path,
        script: Option<&BuildScriptOutput>,
    ) -> Result<(), BuildError> {
        if let Some(parent) = unit.output.parent() {
            std::fs::create_dir_all(parent).map_err(|source| BuildError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }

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
                CrateType::Bin | CrateType::BuildScript => "bin",
            })
            .arg("-C")
            .arg(format!("metadata={}", version_stamp(&unit.package)))
            .arg("-L")
            .arg(format!("dependency={}", deps_dir.display()))
            .arg("-o")
            .arg(&unit.output);

        match self.profile {
            Profile::Debug => {
                command.arg("-C").arg("debuginfo=2");
            }
            Profile::Release => {
                command.arg("-C").arg("opt-level=3");
            }
        }

        for dependency in &unit.dependencies {
            let Some(path) = self.libraries.get(&dependency.package) else {
                return Err(BuildError::UnresolvedDependency {
                    package: unit.package.to_string(),
                    dependency: dependency.extern_name.clone(),
                });
            };

            command
                .arg("--extern")
                .arg(format!("{}={}", dependency.extern_name, path.display()));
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

        Ok(())
    }

    /// Runs a compiled build script and parses its directives.
    fn run_build_script(
        &self,
        unit: &Unit,
        toolchain: &Toolchain,
    ) -> Result<BuildScriptOutput, BuildError> {
        let out_dir = unit
            .output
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

        let mut command = Command::new(&unit.output);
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
            path: unit.output.clone(),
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

/// Deterministic stamp distinguishing versions of the same crate.
fn version_stamp(key: &PackageKey) -> String {
    key.version.as_ref().map_or_else(
        || "0".to_owned(),
        |version| version.to_string().replace('.', "_"),
    )
}

/// Orders packages so every package comes after its local dependencies.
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
    libraries: &BTreeMap<PackageKey, PathBuf>,
    kinds: &[DependencyKind],
) -> Result<Vec<UnitDependency>, BuildError> {
    let resolved = resolution
        .packages
        .get(key)
        .map(|package| package.dependencies.clone())
        .unwrap_or_default();

    let mut dependencies = Vec::new();

    for declaration in package
        .dependencies
        .iter()
        .filter(|dependency| kinds.contains(&dependency.kind))
    {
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

        if !libraries.contains_key(resolved) {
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
    use std::path::PathBuf;

    use openbuild_manifest::{Package, Workspace};
    use openbuild_resolve::{PackageKey, Resolution, ResolvedPackage};
    use semver::Version;

    use super::{BuildPlan, CrateType, Profile};

    fn package(name: &str) -> Package {
        let mut package = Package::new(name, Version::new(0, 1, 0));
        package.root = PathBuf::from(name);
        package.manifest_path = PathBuf::from(name).join("Cargo.toml");

        package
    }

    #[test]
    fn rejects_packages_without_local_sources() {
        let workspace = Workspace {
            root: PathBuf::from("."),
            manifest_path: PathBuf::from("Cargo.toml"),
            resolver: openbuild_manifest::Resolver::V3,
            packages: vec![package("app")],
            default_members: Vec::new(),
            exclude: Vec::new(),
            dependencies: std::collections::BTreeMap::new(),
            package: openbuild_manifest::PackageMetadata::default(),
            profiles: std::collections::BTreeMap::new(),
        };

        let key = PackageKey {
            name: "serde".to_owned(),
            version: Some(Version::new(1, 0, 0)),
            source: Some("registry+https://github.com/rust-lang/crates.io-index".to_owned()),
        };
        let resolution = Resolution {
            packages: std::collections::BTreeMap::from([(key, ResolvedPackage::default())]),
            roots: Vec::new(),
        };

        let error = BuildPlan::new(&workspace, &resolution, Profile::Debug, "target")
            .expect_err("registry sources are not supported yet");
        assert!(error.to_string().contains("registry or Git source"));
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

        let workspace = Workspace {
            root: PathBuf::from("."),
            manifest_path: PathBuf::from("Cargo.toml"),
            resolver: openbuild_manifest::Resolver::V3,
            packages: vec![app.clone(), core.clone()],
            default_members: Vec::new(),
            exclude: Vec::new(),
            dependencies: std::collections::BTreeMap::new(),
            package: openbuild_manifest::PackageMetadata::default(),
            profiles: std::collections::BTreeMap::new(),
        };

        let app_key = PackageKey::local(&app);
        let core_key = PackageKey::local(&core);
        let resolution = Resolution {
            packages: std::collections::BTreeMap::from([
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

        let plan =
            BuildPlan::new(&workspace, &resolution, Profile::Debug, "target").expect("plans");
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
}
