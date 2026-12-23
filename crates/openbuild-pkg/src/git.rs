//! Git dependency support interface.
//!
//! A pure-Rust `gix` backend is planned for a later phase. This phase fixes
//! the provider contract so the rest of the tool can model Git sources
//! without pulling a large dependency tree into the workspace.

use std::path::Path;

use gix::bstr::ByteSlice as _;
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

    /// Deterministic identity of this spec, used as a cache key.
    #[must_use]
    pub fn key(&self) -> String {
        match &self.reference {
            GitReference::DefaultBranch => format!("{}#HEAD", self.url),
            GitReference::Named(name) => format!("{}#{name}", self.url),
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

/// Git provider used when no backend is desired (for example in tests).
#[derive(Debug, Clone, Copy, Default)]
pub struct UnsupportedGit;

impl GitProvider for UnsupportedGit {
    fn checkout(&self, spec: &GitSpec, _destination: &Path) -> Result<GitCheckout, PkgError> {
        Err(PkgError::Git {
            url: spec.url.clone(),
            message: "no Git backend is configured".to_owned(),
        })
    }
}

/// Pure-Rust Git provider backed by `gix`.
///
/// Repositories are mirrored as bare clones under `cache_root`, keyed by the
/// SHA-256 of their URL, and updated on every checkout. The requested
/// reference is resolved locally, then its tree is written into the
/// destination without creating a `.git` directory there: a checkout is just
/// the source files of one commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GixGitProvider {
    cache_root: std::path::PathBuf,
}

impl GixGitProvider {
    /// Creates a provider caching repositories under `cache_root`.
    pub fn new(cache_root: impl Into<std::path::PathBuf>) -> Self {
        Self {
            cache_root: cache_root.into(),
        }
    }

    /// Directory holding the bare mirror of `url`.
    #[must_use]
    pub fn cache_dir(&self, url: &str) -> std::path::PathBuf {
        self.cache_root
            .join(crate::hash::sha256_hex(url.as_bytes()))
    }

    fn open_or_clone(&self, spec: &GitSpec) -> Result<gix::Repository, PkgError> {
        let cache = self.cache_dir(&spec.url);

        if cache.join("HEAD").is_file() {
            let repo = gix::open(&cache).map_err(|error| git_error(spec, &error))?;
            Self::fetch(&repo, spec)?;
            return Ok(repo);
        }

        std::fs::create_dir_all(&self.cache_root).map_err(|source| PkgError::Io {
            path: self.cache_root.clone(),
            source,
        })?;

        let staging =
            self.cache_root
                .join(format!(".tmp-{}-{}", std::process::id(), next_temp_id()));

        let mut prepare = gix::prepare_clone_bare(spec.url.as_str(), &staging)
            .map_err(|error| git_error(spec, &error))?;
        let interrupt = std::sync::atomic::AtomicBool::new(false);
        let (repo, _outcome) = prepare
            .fetch_only(gix::progress::Discard, &interrupt)
            .map_err(|error| git_error(spec, &error))?;
        drop(repo);

        if let Err(source) = std::fs::rename(&staging, &cache) {
            let _ = std::fs::remove_dir_all(&staging);
            if !cache.join("HEAD").is_file() {
                return Err(PkgError::Io {
                    path: cache,
                    source,
                });
            }
        }

        gix::open(&cache).map_err(|error| git_error(spec, &error))
    }

    fn fetch(repo: &gix::Repository, spec: &GitSpec) -> Result<(), PkgError> {
        let mut remote = repo
            .remote_at(spec.url.as_str())
            .map_err(|error| git_error(spec, &error))?;

        let specs = [
            gix::bstr::BStr::new("+refs/heads/*:refs/remotes/origin/*"),
            gix::bstr::BStr::new("+refs/tags/*:refs/tags/*"),
        ];
        remote
            .replace_refspecs(specs, gix::remote::Direction::Fetch)
            .map_err(|error| git_error(spec, &error))?;

        let connection = remote
            .connect(gix::remote::Direction::Fetch)
            .map_err(|error| git_error(spec, &error))?;
        let prepare = connection
            .prepare_fetch(
                gix::progress::Discard,
                gix::remote::ref_map::Options::default(),
            )
            .map_err(|error| git_error(spec, &error))?;
        let interrupt = std::sync::atomic::AtomicBool::new(false);
        prepare
            .receive(gix::progress::Discard, &interrupt)
            .map_err(|error| git_error(spec, &error))?;

        Ok(())
    }

    fn resolve(repo: &gix::Repository, spec: &GitSpec) -> Result<gix::ObjectId, PkgError> {
        let candidates: Vec<String> = match &spec.reference {
            GitReference::DefaultBranch => {
                vec!["HEAD".to_owned(), "refs/remotes/origin/HEAD".to_owned()]
            }
            GitReference::Named(name) => vec![
                name.clone(),
                format!("refs/remotes/origin/{name}"),
                format!("origin/{name}"),
                format!("refs/tags/{name}"),
            ],
        };

        for candidate in &candidates {
            if let Ok(id) = repo.rev_parse_single(candidate.as_str()) {
                return Ok(id.detach());
            }
        }

        Err(PkgError::Git {
            url: spec.url.clone(),
            message: format!(
                "reference `{}` was not found",
                match &spec.reference {
                    GitReference::DefaultBranch => "HEAD",
                    GitReference::Named(name) => name,
                }
            ),
        })
    }
}

impl GitProvider for GixGitProvider {
    fn checkout(&self, spec: &GitSpec, destination: &Path) -> Result<GitCheckout, PkgError> {
        let repo = self.open_or_clone(spec)?;
        let oid = Self::resolve(&repo, spec)?;

        let commit = repo
            .find_object(oid)
            .map_err(|error| git_error(spec, &error))?
            .peel_to_commit()
            .map_err(|error| git_error(spec, &error))?;
        let tree = commit.tree().map_err(|error| git_error(spec, &error))?;

        let parent = destination.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|source| PkgError::Io {
            path: parent.to_path_buf(),
            source,
        })?;

        let staging = parent.join(format!(
            ".tmp-git-{}-{}",
            std::process::id(),
            next_temp_id()
        ));

        if let Err(error) = materialize(&tree, &staging, &spec.url) {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(error);
        }

        if destination.exists() {
            std::fs::remove_dir_all(destination).map_err(|source| PkgError::Io {
                path: destination.to_path_buf(),
                source,
            })?;
        }

        std::fs::rename(&staging, destination).map_err(|source| PkgError::Io {
            path: destination.to_path_buf(),
            source,
        })?;

        Ok(GitCheckout {
            path: destination.to_path_buf(),
            revision: oid.to_string(),
        })
    }
}

fn git_error(spec: &GitSpec, error: &dyn std::error::Error) -> PkgError {
    PkgError::Git {
        url: spec.url.clone(),
        message: error.to_string(),
    }
}

fn next_temp_id() -> u64 {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Writes the contents of `tree` into `destination`.
fn materialize(tree: &gix::Tree<'_>, destination: &Path, url: &str) -> Result<(), PkgError> {
    std::fs::create_dir_all(destination).map_err(|source| PkgError::Io {
        path: destination.to_path_buf(),
        source,
    })?;

    for entry in tree.iter() {
        let entry = entry.map_err(|error| PkgError::Git {
            url: url.to_owned(),
            message: format!("failed to decode tree entry: {error}"),
        })?;

        let name = entry.filename();
        let name = name.to_str().map_err(|_| PkgError::UnsafeGitPath {
            name: name.to_string(),
        })?;
        let path = destination.join(validate_name(name)?);
        let mode = entry.mode();

        if mode.is_tree() {
            let object = entry.object().map_err(|error| object_error(url, &error))?;
            materialize(&object.into_tree(), &path, url)?;
        } else if mode.is_link() {
            let object = entry.object().map_err(|error| object_error(url, &error))?;
            let blob = object.into_blob();
            write_symlink(&path, &blob.data)?;
        } else if mode.is_blob() {
            let object = entry.object().map_err(|error| object_error(url, &error))?;
            let blob = object.into_blob();
            std::fs::write(&path, &blob.data).map_err(|source| PkgError::Io {
                path: path.clone(),
                source,
            })?;
            #[cfg(unix)]
            set_executable(&path, mode.is_executable())?;
        }
        // Submodule commits are not materialized.
    }

    Ok(())
}

/// Rejects names that could escape the destination directory.
fn validate_name(name: &str) -> Result<&str, PkgError> {
    let unsafe_name = name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\', '\0'])
        || name.contains(':');

    if unsafe_name {
        return Err(PkgError::UnsafeGitPath {
            name: name.to_owned(),
        });
    }

    Ok(name)
}

fn object_error(url: &str, error: &dyn std::error::Error) -> PkgError {
    PkgError::Git {
        url: url.to_owned(),
        message: format!("failed to read git object: {error}"),
    }
}

#[cfg(unix)]
fn write_symlink(path: &Path, target: &[u8]) -> Result<(), PkgError> {
    use std::os::unix::ffi::OsStrExt as _;

    std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), path).map_err(|source| {
        PkgError::Io {
            path: path.to_path_buf(),
            source,
        }
    })
}

#[cfg(not(unix))]
fn write_symlink(path: &Path, target: &[u8]) -> Result<(), PkgError> {
    // Windows symlinks need privileges; store the target as a regular file.
    std::fs::write(path, target).map_err(|source| PkgError::Io {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(unix)]
fn set_executable(path: &Path, executable: bool) -> Result<(), PkgError> {
    use std::os::unix::fs::PermissionsExt as _;

    if executable {
        let mut permissions = std::fs::metadata(path)
            .map_err(|source| PkgError::Io {
                path: path.to_path_buf(),
                source,
            })?
            .permissions();
        permissions.set_mode(permissions.mode() | 0o111);
        std::fs::set_permissions(path, permissions).map_err(|source| PkgError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    }

    Ok(())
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
            .expect_err("no backend");

        assert!(error.to_string().contains("no Git backend"));
    }

    #[test]
    fn rejects_tree_names_that_escape_the_destination() {
        for name in ["", ".", "..", "../escape", "a/b", "a\\b", "C:evil"] {
            assert!(
                super::validate_name(name).is_err(),
                "`{name}` must be rejected"
            );
        }

        assert_eq!(super::validate_name("lib.rs").expect("safe"), "lib.rs");
        assert_eq!(super::validate_name("src").expect("safe"), "src");
    }

    #[test]
    fn keys_the_cache_by_url() {
        let provider = super::GixGitProvider::new("cache");
        let first = provider.cache_dir("https://example.com/a.git");
        let second = provider.cache_dir("https://example.com/b.git");

        assert_eq!(
            first,
            provider.cache_dir("https://example.com/a.git"),
            "stable key"
        );
        assert_ne!(first, second);
    }
}
