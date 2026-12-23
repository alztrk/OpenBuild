//! Dependency resolution for OpenBuild.
//!
//! The long-term home of the PubGrub resolver, MSRV-aware resolution
//! (`resolver = "3"`), feature unification and `cfg()` target evaluation.
//! Depends on `openbuild-manifest` and `openbuild-pkg`.

use openbuild_manifest::Manifest;
use openbuild_pkg::PackageId;

/// A resolved dependency edge between two packages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedEdge {
    /// Package the edge starts from.
    pub from: PackageId,
    /// Package the edge points to.
    pub to: PackageId,
}

/// The outcome of a resolution pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    /// Root package of the resolution.
    pub root: PackageId,
    /// Resolved dependency edges.
    pub edges: Vec<ResolvedEdge>,
}

impl Resolution {
    /// Starts a resolution for the package described by `manifest`.
    #[must_use]
    pub fn new(manifest: &Manifest) -> Self {
        Self {
            root: PackageId::from_manifest(manifest),
            edges: Vec::new(),
        }
    }

    /// Records a resolved dependency edge.
    pub fn push(&mut self, from: PackageId, to: PackageId) {
        self.edges.push(ResolvedEdge { from, to });
    }
}

#[cfg(test)]
mod tests {
    use openbuild_manifest::Manifest;
    use openbuild_pkg::PackageId;

    use super::Resolution;

    #[test]
    fn records_edges_from_the_manifest_root() {
        let manifest = Manifest::new("app", "0.1.0");
        let mut resolution = Resolution::new(&manifest);

        resolution.push(
            PackageId {
                name: "app".to_owned(),
            },
            PackageId {
                name: "core".to_owned(),
            },
        );

        assert_eq!(resolution.root.name, "app");
        assert_eq!(resolution.edges.len(), 1);
    }
}
