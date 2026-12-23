//! Build engine for OpenBuild.
//!
//! The engine owns the unit graph and orchestrates every lower layer: it
//! schedules units along the critical path, drives `rustc` pipelining, builds
//! proc-macros for the host and runs the linker. It depends on every crate
//! below it and must never be depended on by them.

use openbuild_buildscript::BuildScript;
use openbuild_cas::Cas;
use openbuild_manifest::Manifest;
use openbuild_pkg::PackageId;
use openbuild_resolve::Resolution;
use openbuild_toolchain::Toolchain;

/// A single build session: one manifest, its resolution and its store.
#[derive(Debug)]
pub struct Session {
    /// Package manifest the session was created for.
    pub manifest: Manifest,
    /// Resolved dependency graph of the session.
    pub resolution: Resolution,
    /// Content-addressed store backing the session.
    pub cas: Cas,
}

impl Session {
    /// Creates a build session.
    #[must_use]
    pub fn new(manifest: Manifest, resolution: Resolution, cas: Cas) -> Self {
        Self {
            manifest,
            resolution,
            cas,
        }
    }

    /// Returns the identifier of the session's root package.
    #[must_use]
    pub fn root_package(&self) -> PackageId {
        PackageId::from_manifest(&self.manifest)
    }

    /// Plans the build script of the session's root package.
    #[must_use]
    pub fn build_script(&self, toolchain: &Toolchain) -> BuildScript {
        BuildScript::new(&self.manifest, toolchain)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use openbuild_cas::Cas;
    use openbuild_manifest::Manifest;
    use openbuild_resolve::Resolution;
    use openbuild_toolchain::Toolchain;

    use super::Session;

    #[test]
    fn exposes_root_package_and_build_script() {
        let manifest = Manifest::new("demo", "0.1.0");
        let resolution = Resolution::new(&manifest);
        let toolchain = Toolchain::new("stable");
        let session = Session::new(manifest, resolution, Cas::new("cache"));

        assert_eq!(session.root_package().name, "demo");
        assert_eq!(session.build_script(&toolchain).package, "demo");
        assert_eq!(session.cas.root(), Path::new("cache"));
    }
}
