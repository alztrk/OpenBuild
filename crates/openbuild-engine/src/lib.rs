//! Build engine for OpenBuild.
//!
//! The engine owns the unit graph and orchestrates every lower layer: it
//! schedules units along the critical path, drives `rustc` pipelining, builds
//! proc-macros for the host and runs the linker. It depends on every crate
//! below it and must never be depended on by them.

use openbuild_buildscript::BuildScript;
use openbuild_cas::Cas;
use openbuild_manifest::Package;
use openbuild_pkg::PackageId;
use openbuild_resolve::Resolution;
use openbuild_toolchain::Toolchain;

/// A single build session: one package, its resolution and its store.
#[derive(Debug)]
pub struct Session {
    /// Package the session was created for.
    pub package: Package,
    /// Resolved dependency graph of the session.
    pub resolution: Resolution,
    /// Content-addressed store backing the session.
    pub cas: Cas,
}

impl Session {
    /// Creates a build session.
    #[must_use]
    pub fn new(package: Package, resolution: Resolution, cas: Cas) -> Self {
        Self {
            package,
            resolution,
            cas,
        }
    }

    /// Returns the identifier of the session's root package.
    #[must_use]
    pub fn root_package(&self) -> PackageId {
        PackageId::from_manifest(&self.package)
    }

    /// Plans the build script of the session's root package.
    #[must_use]
    pub fn build_script(&self, toolchain: &Toolchain) -> BuildScript {
        BuildScript::new(&self.package, toolchain)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use openbuild_cas::Cas;
    use openbuild_manifest::Package;
    use openbuild_resolve::Resolution;
    use openbuild_toolchain::Toolchain;
    use semver::Version;

    use super::Session;

    #[test]
    fn exposes_root_package_and_build_script() {
        let package = Package::new("demo", Version::new(0, 1, 0));
        let toolchain = Toolchain::new("stable");
        let session = Session::new(package, Resolution::default(), Cas::new("cache"));

        assert_eq!(session.root_package().name, "demo");
        assert_eq!(session.build_script(&toolchain).package, "demo");
        assert_eq!(session.cas.root(), Path::new("cache"));
    }
}
