//! The shared internal data model for workspaces, packages and their
//! dependencies.
//!
//! Both `Cargo.toml` and the native `openbuild.toml` are parsed into this
//! model, so downstream crates never need to know which format was read.

use std::collections::BTreeMap;
use std::path::PathBuf;

use semver::{Version, VersionReq};

/// Rust edition of a package.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize,
)]
pub enum Edition {
    /// Edition 2015, the default when the manifest omits it.
    #[default]
    E2015,
    /// Edition 2018.
    E2018,
    /// Edition 2021.
    E2021,
    /// Edition 2024.
    E2024,
}

impl Edition {
    /// Parses an edition from its manifest string.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "2015" => Some(Self::E2015),
            "2018" => Some(Self::E2018),
            "2021" => Some(Self::E2021),
            "2024" => Some(Self::E2024),
            _ => None,
        }
    }

    /// Returns the edition as written in a manifest.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::E2015 => "2015",
            Self::E2018 => "2018",
            Self::E2021 => "2021",
            Self::E2024 => "2024",
        }
    }
}

/// Dependency resolver version in effect for a workspace.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Resolver {
    /// Resolver v1: features unified across host and target.
    #[default]
    V1,
    /// Resolver v2: host and target features kept separate.
    V2,
    /// Resolver v3: v2 plus MSRV-aware version selection.
    V3,
}

impl Resolver {
    /// Parses a resolver from its manifest string (`"1"`, `"2"`, `"3"`).
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "1" => Some(Self::V1),
            "2" => Some(Self::V2),
            "3" => Some(Self::V3),
            _ => None,
        }
    }

    /// Returns the resolver Cargo uses by default for an edition.
    #[must_use]
    pub fn for_edition(edition: Edition) -> Self {
        match edition {
            Edition::E2015 | Edition::E2018 => Self::V1,
            Edition::E2021 => Self::V2,
            Edition::E2024 => Self::V3,
        }
    }

    /// Whether the resolver keeps host and target features separate.
    #[must_use]
    pub fn separates_host_and_target(self) -> bool {
        matches!(self, Self::V2 | Self::V3)
    }

    /// Whether version selection should prefer releases compatible with the
    /// workspace's declared `rust-version` (resolver v3).
    #[must_use]
    pub fn msrv_aware(self) -> bool {
        matches!(self, Self::V3)
    }
}

/// Kind of build target declared by a package.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum TargetKind {
    /// Library target.
    Lib,
    /// Procedural-macro library target.
    ProcMacro,
    /// Binary target.
    Bin,
    /// Integration test target.
    Test,
    /// Example target.
    Example,
    /// Benchmark target.
    Bench,
    /// Build script.
    BuildScript,
}

/// A build target of a package.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Target {
    /// Target name.
    pub name: String,
    /// Target kind.
    pub kind: TargetKind,
    /// Path to the target source, relative to the package root.
    pub src_path: PathBuf,
}

/// Kind of dependency edge.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum DependencyKind {
    /// Regular dependency.
    Normal,
    /// Development-only dependency.
    Dev,
    /// Build-script dependency.
    Build,
}

impl DependencyKind {
    /// Section name of this kind in a manifest.
    #[must_use]
    pub fn section(self) -> &'static str {
        match self {
            Self::Normal => "dependencies",
            Self::Dev => "dev-dependencies",
            Self::Build => "build-dependencies",
        }
    }
}

/// Where a dependency comes from.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DependencySource {
    /// A registry package.
    Registry {
        /// Version requirement.
        req: VersionReq,
        /// Registry name, if not crates.io.
        registry: Option<String>,
    },
    /// A local path.
    Path {
        /// Path as written in the manifest.
        path: PathBuf,
    },
    /// A Git repository.
    Git {
        /// Repository URL.
        url: String,
        /// Branch, tag or revision, if requested.
        reference: Option<String>,
    },
}

/// A single dependency declaration.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Dependency {
    /// Name the dependency is referred to by (it may be renamed).
    pub name: String,
    /// Real package name when the dependency is renamed via `package`.
    pub package: Option<String>,
    /// Where the dependency comes from.
    pub source: DependencySource,
    /// Dependency kind.
    pub kind: DependencyKind,
    /// Target filter (`cfg(...)` expression or target triple) for
    /// target-specific dependencies.
    pub target: Option<String>,
    /// Requested features.
    pub features: Vec<String>,
    /// Whether default features are enabled.
    pub default_features: bool,
    /// Whether the dependency is optional.
    pub optional: bool,
}

impl Dependency {
    /// Name of the package this dependency resolves to.
    #[must_use]
    pub fn package_name(&self) -> &str {
        self.package.as_deref().unwrap_or(&self.name)
    }
}

/// Metadata shared across the members of a workspace
/// (`workspace.package`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageMetadata {
    /// Shared package version.
    pub version: Option<Version>,
    /// Shared Rust edition.
    pub edition: Option<Edition>,
    /// Shared MSRV.
    pub rust_version: Option<String>,
    /// Shared license expression.
    pub license: Option<String>,
    /// Shared authors.
    pub authors: Option<Vec<String>>,
    /// Shared description.
    pub description: Option<String>,
    /// Shared homepage.
    pub homepage: Option<String>,
    /// Shared repository.
    pub repository: Option<String>,
    /// Shared documentation site.
    pub documentation: Option<String>,
}

/// A loaded package.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Package {
    /// Package name.
    pub name: String,
    /// Package version.
    pub version: Version,
    /// Rust edition.
    pub edition: Edition,
    /// Declared MSRV.
    pub rust_version: Option<String>,
    /// License expression.
    pub license: Option<String>,
    /// Authors declared via `package.authors`.
    pub authors: Vec<String>,
    /// Description declared via `package.description`.
    pub description: Option<String>,
    /// Homepage declared via `package.homepage`.
    pub homepage: Option<String>,
    /// Repository declared via `package.repository`.
    pub repository: Option<String>,
    /// Documentation site declared via `package.documentation`.
    pub documentation: Option<String>,
    /// Native library name declared via `package.links`, if any.
    pub links: Option<String>,
    /// Directory containing the package manifest.
    pub root: PathBuf,
    /// Manifest file the package was loaded from.
    pub manifest_path: PathBuf,
    /// Build targets, including the build script.
    pub targets: Vec<Target>,
    /// Dependency declarations.
    pub dependencies: Vec<Dependency>,
    /// Feature definitions.
    pub features: BTreeMap<String, Vec<String>>,
}

impl Package {
    /// Creates a package with the given identity and no targets,
    /// dependencies or features.
    #[must_use]
    pub fn new(name: impl Into<String>, version: Version) -> Self {
        Self {
            name: name.into(),
            version,
            edition: Edition::default(),
            rust_version: None,
            license: None,
            authors: Vec::new(),
            description: None,
            homepage: None,
            repository: None,
            documentation: None,
            links: None,
            root: PathBuf::new(),
            manifest_path: PathBuf::new(),
            targets: Vec::new(),
            dependencies: Vec::new(),
            features: BTreeMap::new(),
        }
    }

    /// Iterates over the dependencies of a given kind.
    pub fn dependencies_of_kind(&self, kind: DependencyKind) -> impl Iterator<Item = &Dependency> {
        self.dependencies.iter().filter(move |dep| dep.kind == kind)
    }

    /// Returns the build script target, if the package has one.
    #[must_use]
    pub fn build_script(&self) -> Option<&Target> {
        self.targets
            .iter()
            .find(|target| target.kind == TargetKind::BuildScript)
    }
}

/// A profile table from a manifest.
#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    /// Profile name, e.g. `dev` or `release`.
    pub name: String,
    /// Raw settings of the profile table.
    pub settings: BTreeMap<String, toml::Value>,
}

/// A fully loaded workspace.
#[derive(Debug, Clone)]
pub struct Workspace {
    /// Root directory of the workspace.
    pub root: PathBuf,
    /// Manifest used for the workspace root.
    pub manifest_path: PathBuf,
    /// Resolver in effect.
    pub resolver: Resolver,
    /// Member packages, sorted by name.
    pub packages: Vec<Package>,
    /// Default members, as written in the manifest.
    pub default_members: Vec<String>,
    /// Excluded path patterns.
    pub exclude: Vec<String>,
    /// Shared dependency table (`workspace.dependencies`).
    pub dependencies: BTreeMap<String, Dependency>,
    /// Shared package metadata (`workspace.package`).
    pub package: PackageMetadata,
    /// Profile tables, keyed by profile name.
    pub profiles: BTreeMap<String, Profile>,
}

impl Workspace {
    /// Returns a member package by name.
    #[must_use]
    pub fn member(&self, name: &str) -> Option<&Package> {
        self.packages.iter().find(|package| package.name == name)
    }
}
