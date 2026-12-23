//! Manifest, lockfile and configuration parsing for OpenBuild.
//!
//! This crate owns the data model of `Cargo.toml`, `Cargo.lock` (v3/v4),
//! workspace inheritance and OpenBuild configuration. It sits at the bottom of
//! the crate graph and must not depend on any other `openbuild-*` crate.

/// A package manifest as declared by a project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// Package name.
    pub name: String,
    /// Package version as declared in the manifest.
    pub version: String,
}

impl Manifest {
    /// Creates a manifest from its declared fields.
    #[must_use]
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Manifest;

    #[test]
    fn keeps_declared_fields() {
        let manifest = Manifest::new("demo", "0.1.0");

        assert_eq!(manifest.name, "demo");
        assert_eq!(manifest.version, "0.1.0");
    }
}
