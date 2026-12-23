//! Dependency resolution for OpenBuild.
//!
//! This crate evaluates target `cfg()` expressions, unifies features across
//! the local workspace and path dependencies, and reconstructs the dependency
//! graph from the lockfile. It depends on `openbuild-manifest`.

mod error;
mod features;
mod graph;
mod platform;
mod resolution;

pub use error::ResolveError;
pub use platform::Platform;
pub use resolution::{PackageKey, Resolution, ResolvedPackage, resolve};
