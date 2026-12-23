//! IDE and editor integration for OpenBuild.
//!
//! Will generate `rust-project.json` for `rust-analyzer`, expose
//! machine-readable metadata and drive flycheck integration. Depends on
//! `openbuild-engine`.

use openbuild_engine::Session;

/// Description of a project as seen by editor clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectInfo {
    /// Name of the root package.
    pub package: String,
    /// Version of the root package.
    pub version: String,
    /// Version of the OpenBuild IDE integration.
    pub server_version: &'static str,
}

impl ProjectInfo {
    /// Creates a project description.
    #[must_use]
    pub fn new(package: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            package: package.into(),
            version: version.into(),
            server_version: env!("CARGO_PKG_VERSION"),
        }
    }

    /// Describes a build session for editor clients.
    #[must_use]
    pub fn from_session(session: &Session<'_>) -> Self {
        match session.workspace.packages.first() {
            Some(package) => Self::new(package.name.as_str(), package.version.to_string()),
            None => Self::new("workspace", "0.0.0"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ProjectInfo;

    #[test]
    fn advertises_the_integration_version() {
        let info = ProjectInfo::new("demo", "0.1.0");

        assert_eq!(info.package, "demo");
        assert_eq!(info.server_version, env!("CARGO_PKG_VERSION"));
    }
}
