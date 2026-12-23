//! Errors produced during dependency resolution.

use std::path::PathBuf;

use thiserror::Error;

use openbuild_manifest::ManifestError;

/// Errors produced during dependency resolution.
#[derive(Debug, Error)]
pub enum ResolveError {
    /// Loading a manifest or lockfile failed.
    #[error(transparent)]
    Manifest(#[from] ManifestError),
    /// The target triple is not known.
    #[error("unknown target triple `{triple}`")]
    UnknownTarget {
        /// Triple that could not be resolved.
        triple: String,
    },
    /// A `cfg()` expression could not be parsed.
    #[error("invalid cfg expression `{expr}`: {source}")]
    InvalidCfg {
        /// Expression as written.
        expr: String,
        /// Underlying parse error.
        #[source]
        source: cfg_expr::ParseError,
    },
    /// A feature is not defined by its package.
    #[error("package `{package}` does not define feature `{feature}`")]
    UnknownFeature {
        /// Package that owns the feature table.
        package: String,
        /// Feature that was requested.
        feature: String,
    },
    /// A dependency referenced by a feature is not declared.
    #[error("package `{package}` does not declare dependency `{dependency}`")]
    UnknownDependency {
        /// Package that owns the dependency table.
        package: String,
        /// Dependency that was referenced.
        dependency: String,
    },
    /// A path dependency was not loaded into the package set.
    #[error("path dependency `{path}` was not loaded")]
    PathNotFound {
        /// Path that could not be matched to a package.
        path: PathBuf,
    },
    /// A dependency cycle was found among local packages.
    #[error("cyclic package dependency: {chain}")]
    Cycle {
        /// The cycle, rendered as `a -> b -> a`.
        chain: String,
    },
    /// A lockfile dependency entry could not be matched to a package.
    #[error("lockfile entry `{entry}`: {message}")]
    LockEntry {
        /// Entry as written in the lockfile.
        entry: String,
        /// Why it could not be matched.
        message: String,
    },
    /// Two local packages share a name and version.
    #[error("package `{package}` v{version} is defined in both `{first}` and `{second}`")]
    DuplicatePackage {
        /// Package name.
        package: String,
        /// Package version.
        version: String,
        /// First package root.
        first: PathBuf,
        /// Second package root.
        second: PathBuf,
    },
    /// A package source failed while resolving.
    #[error(transparent)]
    Package(#[from] openbuild_pkg::PkgError),
    /// No set of versions satisfies the requirements.
    #[error("version solving failed:\n{report}")]
    Unsatisfiable {
        /// PubGrub's human-readable conflict explanation.
        report: String,
    },
    /// A Git dependency was found while resolving without a lockfile.
    #[error("git dependency `{url}` requires a lockfile: only locked Git dependencies are fetched")]
    GitRequiresLockfile {
        /// Repository URL.
        url: String,
    },
}
