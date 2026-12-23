//! Package sources for OpenBuild: registries, Git and path packages.
//!
//! This crate will host the crates.io sparse index client, parallel `.crate`
//! downloads, `gix`-based Git sources and vendoring. It depends only on
//! `openbuild-manifest`.

use openbuild_manifest::Package;

/// Stable identifier of a package within a build graph.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PackageId {
    /// Package name.
    pub name: String,
}

impl PackageId {
    /// Derives the package identifier from a manifest.
    #[must_use]
    pub fn from_manifest(manifest: &Package) -> Self {
        Self {
            name: manifest.name.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use openbuild_manifest::Package;
    use semver::Version;

    use super::PackageId;

    #[test]
    fn derives_id_from_manifest() {
        let manifest = Package::new("demo", Version::new(0, 1, 0));

        assert_eq!(PackageId::from_manifest(&manifest).name, "demo");
    }
}
