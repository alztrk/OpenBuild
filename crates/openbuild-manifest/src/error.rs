//! Errors produced while loading manifests and lockfiles.

use std::path::PathBuf;

use thiserror::Error;

/// Errors produced while loading manifests and lockfiles.
#[derive(Debug, Error)]
pub enum ManifestError {
    /// An I/O operation failed.
    #[error("failed to access `{path}`: {source}")]
    Io {
        /// Path that failed.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
    /// A manifest or lockfile is not valid TOML.
    #[error("invalid TOML in `{path}`: {source}")]
    Toml {
        /// Path that failed.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: Box<toml::de::Error>,
    },
    /// No manifest was found at the given location.
    #[error("no `openbuild.toml` or `Cargo.toml` found at `{path}`")]
    MissingManifest {
        /// Location that was searched.
        path: PathBuf,
    },
    /// A required field is missing.
    #[error("`{path}` is missing required field `{field}`")]
    MissingField {
        /// Manifest being parsed.
        path: PathBuf,
        /// Name of the missing field.
        field: String,
    },
    /// A field has an unexpected type or value.
    #[error("`{path}`: invalid `{field}`: {message}")]
    InvalidField {
        /// Manifest being parsed.
        path: PathBuf,
        /// Name of the field.
        field: String,
        /// Why the value is invalid.
        message: String,
    },
    /// A field inherits from the workspace, but the workspace does not define it.
    #[error("`{path}`: `{field}.workspace = true`, but the workspace does not define `{field}`")]
    MissingWorkspaceField {
        /// Manifest being parsed.
        path: PathBuf,
        /// Name of the field.
        field: String,
    },
    /// A dependency inherits from the workspace, but the workspace does not define it.
    #[error(
        "`{path}`: dependency `{name}` uses `workspace = true`, but it is not in `workspace.dependencies`"
    )]
    UnknownWorkspaceDependency {
        /// Manifest being parsed.
        path: PathBuf,
        /// Name of the dependency.
        name: String,
    },
    /// A package version is not valid SemVer.
    #[error("`{path}`: invalid version `{version}`: {source}")]
    Version {
        /// Manifest being parsed.
        path: PathBuf,
        /// Version string as written.
        version: String,
        /// Underlying error.
        #[source]
        source: semver::Error,
    },
    /// A version requirement is not valid.
    #[error("`{path}`: invalid version requirement `{req}` for `{name}`: {source}")]
    VersionReq {
        /// Manifest being parsed.
        path: PathBuf,
        /// Dependency name.
        name: String,
        /// Requirement as written.
        req: String,
        /// Underlying error.
        #[source]
        source: semver::Error,
    },
    /// A workspace member path does not exist or has no manifest.
    #[error("workspace member `{member}` not found under `{root}`")]
    MissingMember {
        /// Workspace root.
        root: PathBuf,
        /// Member pattern or path as written.
        member: String,
    },
    /// A lockfile has an unsupported format version.
    #[error("`{path}`: unsupported lockfile version {version} (expected 3 or 4)")]
    UnsupportedLockfile {
        /// Lockfile being parsed.
        path: PathBuf,
        /// Version found in the file.
        version: u64,
    },
    /// A lockfile package entry could not be decoded.
    #[error("`{path}`: invalid lockfile entry: {message}")]
    InvalidLockEntry {
        /// Lockfile being parsed.
        path: PathBuf,
        /// What is wrong with the entry.
        message: String,
    },
    /// A lockfile could not be serialized.
    #[error("failed to serialize lockfile: {source}")]
    Serialize {
        /// Underlying error.
        #[source]
        source: Box<toml::ser::Error>,
    },
}
