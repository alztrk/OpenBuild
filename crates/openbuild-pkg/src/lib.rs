//! Package sources for OpenBuild: registries, Git and path packages.
//!
//! This crate implements the sparse registry index client, the immutable
//! content-addressed source pool, parallel `.crate` downloads and a Git
//! provider interface. It depends only on `openbuild-manifest` and never
//! consults the Cargo home.

mod config;
mod download;
mod error;
mod git;
mod hash;
mod http;
mod id;
mod index;
mod pool;

pub use config::{
    DEFAULT_DOWNLOAD_URL, DEFAULT_INDEX_URL, DOWNLOAD_URL_ENV, HOME_ENV, INDEX_URL_ENV, PkgConfig,
    default_home,
};
pub use download::{CrateDownload, DownloadReport, crate_url, ensure_crates};
pub use error::PkgError;
pub use git::{GitCheckout, GitProvider, GitReference, GitSpec, GixGitProvider, UnsupportedGit};
pub use hash::sha256_hex;
pub use http::{HttpRequest, HttpResponse, HttpTransport, UreqTransport};
pub use id::PackageId;
pub use index::{
    IndexDependency, IndexVersion, MemoryIndex, PackageIndex, SparseIndex, parse_partial_version,
};
pub use pool::SourcePool;
