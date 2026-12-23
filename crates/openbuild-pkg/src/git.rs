//! Git dependency support interface.
//!
//! A pure-Rust `gix` backend is planned for a later phase. This phase fixes
//! the provider contract so the rest of the tool can model Git sources
//! without pulling a large dependency tree into the workspace.

use std::path::Path;

use openbuild_manifest::{Dependency, DependencySource};

use crate::error::PkgError;

/// A Git reference requested by a dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitReference {
    /// The repository's default branch.
    DefaultBranch,
    /// A branch, tag or revision; the provider resolves it.
    Named(String),
}

/// A Git dependency to check out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSpec {
    /// Repository URL.
    pub url: String,
    /// Requested reference.
    pub reference: GitReference,
}

impl GitSpec {
    /// Creates a spec from a manifest dependency, if it is a Git source.
    #[must_use]
    pub fn from_dependency(dependency: &Dependency) -> Option<Self> {
        match &dependency.source {
            DependencySource::Git { url, reference } => Some(Self {
                url: url.clone(),
                reference: reference
                    .clone()
                    .map_or(GitReference::DefaultBranch, GitReference::Named),
            }),
            DependencySource::Registry { .. } | DependencySource::Path { .. } => None,
        }
    }
}

/// A materialized Git dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitCheckout {
    /// Directory containing the checkout.
    pub path: std::path::PathBuf,
    /// Resolved revision.
    pub revision: String,
}

/// Provider able to materialize Git dependencies.
pub trait GitProvider: Send + Sync {
    /// Checks out `spec` into `destination`.
    fn checkout(&self, spec: &GitSpec, destination: &Path) -> Result<GitCheckout, PkgError>;
}

/// Git provider used until a backend is wired in.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnsupportedGit;

impl GitProvider for UnsupportedGit {
    fn checkout(&self, spec: &GitSpec, _destination: &Path) -> Result<GitCheckout, PkgError> {
        Err(PkgError::Git {
            url: spec.url.clone(),
            message:
                "Git dependencies are not supported yet; the gix backend lands in a later phase"
                    .to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use openbuild_manifest::{Dependency, DependencyKind, DependencySource};

    use super::{GitProvider, GitReference, GitSpec, UnsupportedGit};

    #[test]
    fn models_manifest_git_sources() {
        let dependency = Dependency {
            name: "demo".to_owned(),
            package: None,
            source: DependencySource::Git {
                url: "https://example.com/demo.git".to_owned(),
                reference: Some("main".to_owned()),
            },
            kind: DependencyKind::Normal,
            target: None,
            features: Vec::new(),
            default_features: true,
            optional: false,
        };

        let spec = GitSpec::from_dependency(&dependency).expect("git source");

        assert_eq!(spec.url, "https://example.com/demo.git");
        assert_eq!(spec.reference, GitReference::Named("main".to_owned()));
    }

    #[test]
    fn unsupported_provider_reports_clearly() {
        let spec = GitSpec {
            url: "https://example.com/demo.git".to_owned(),
            reference: GitReference::DefaultBranch,
        };

        let error = UnsupportedGit
            .checkout(&spec, std::path::Path::new("out"))
            .expect_err("not supported");

        assert!(error.to_string().contains("not supported"));
    }
}
