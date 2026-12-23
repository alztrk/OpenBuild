//! Errors produced by package sources.

use std::path::PathBuf;

use thiserror::Error;

/// Errors produced by package sources.
#[derive(Debug, Error)]
pub enum PkgError {
    /// A filesystem operation failed.
    #[error("failed to access `{path}`: {source}")]
    Io {
        /// Path that failed.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
    /// The sparse index returned an error.
    #[error("sparse index error: {source}")]
    Index {
        /// Underlying error.
        #[source]
        source: Box<tame_index::Error>,
    },
    /// An HTTP request failed.
    #[error("HTTP request to `{url}` failed: {message}")]
    Http {
        /// URL that was requested.
        url: String,
        /// What went wrong.
        message: String,
    },
    /// An HTTP response had an unexpected status.
    #[error("HTTP request to `{url}` returned status {status}")]
    HttpStatus {
        /// URL that was requested.
        url: String,
        /// Status code received.
        status: u16,
    },
    /// A crate is not present in the index.
    #[error("crate `{name}` was not found in the index")]
    NotFound {
        /// Crate name.
        name: String,
    },
    /// An index entry is malformed.
    #[error("invalid index entry for `{name}`: {message}")]
    InvalidIndex {
        /// Crate name.
        name: String,
        /// What is wrong with the entry.
        message: String,
    },
    /// A downloaded crate does not match the checksum recorded in the index.
    #[error("checksum mismatch for `{name} {version}`: expected {expected}, got {actual}")]
    ChecksumMismatch {
        /// Crate name.
        name: String,
        /// Crate version.
        version: String,
        /// Checksum recorded in the index or lockfile.
        expected: String,
        /// Checksum of the downloaded bytes.
        actual: String,
    },
    /// A crate archive could not be extracted.
    #[error("failed to extract `{name} {version}`: {source}")]
    Extract {
        /// Crate name.
        name: String,
        /// Crate version.
        version: String,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
    /// A crate required in offline mode is missing from the local pool.
    #[error(
        "`{name} {version}` is not available in `{pool}` and network access is disabled (--offline)"
    )]
    Offline {
        /// Crate name.
        name: String,
        /// Crate version.
        version: String,
        /// Source pool that was searched.
        pool: PathBuf,
    },
    /// An index entry is required in offline mode but is not cached.
    #[error("index entry for `{name}` is not cached and network access is disabled (--offline)")]
    OfflineIndex {
        /// Crate name.
        name: String,
    },
    /// A Git dependency could not be materialized.
    #[error("git dependency `{url}`: {message}")]
    Git {
        /// Repository URL.
        url: String,
        /// What went wrong.
        message: String,
    },
    /// A Git tree contained an entry that cannot be written to disk safely.
    #[error("git tree entry `{name}` is not a safe file name")]
    UnsafeGitPath {
        /// Entry name as stored in the tree.
        name: String,
    },
    /// A path could not be represented as UTF-8.
    #[error("path `{path}` is not valid UTF-8")]
    InvalidPath {
        /// Offending path.
        path: PathBuf,
    },
}
