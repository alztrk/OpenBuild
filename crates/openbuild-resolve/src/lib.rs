//! Dependency resolution for OpenBuild.
//!
//! This crate evaluates target `cfg()` expressions, unifies features across
//! the local workspace and path dependencies, reconstructs the dependency
//! graph from the lockfile, and solves registry dependencies with PubGrub.
//! It depends on `openbuild-manifest` and `openbuild-pkg`.

mod error;
mod features;
mod graph;
mod platform;
mod registry;
mod resolution;

pub use error::ResolveError;
pub use platform::Platform;
pub use registry::{
    RegistryOptions, RegistryPackage, RegistryRequirement, RegistryResolution, ranges_from_req,
    resolve_registry,
};
pub use resolution::{
    PackageKey, Resolution, ResolvedPackage, compose_lockfile, registry_requirements, resolve,
    workspace_packages,
};
