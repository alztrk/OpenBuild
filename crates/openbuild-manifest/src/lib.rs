//! Manifest, lockfile and configuration parsing for OpenBuild.
//!
//! This crate owns the data model of `Cargo.toml`, `Cargo.lock` (v3/v4),
//! workspace inheritance and OpenBuild configuration. It sits at the bottom of
//! the crate graph and must not depend on any other `openbuild-*` crate.
//!
//! `openbuild.toml` is the native manifest format: it accepts the same tables
//! as `Cargo.toml` and takes priority when both files exist in a directory.

mod discovery;
mod error;
mod lockfile;
mod manifest;
mod model;

pub use error::ManifestError;
pub use lockfile::{LockedPackage, Lockfile};
pub use manifest::load_package;
pub use model::{
    Dependency, DependencyKind, DependencySource, Edition, Package, PackageMetadata, Profile,
    Resolver, Target, TargetKind, Workspace,
};
/// Re-exported `toml` module for inspecting raw profile settings.
pub use toml as toml_value;
