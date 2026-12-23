//! Machine-wide content-addressed storage for OpenBuild.
//!
//! Will own the BLAKE3 action cache and content store shared by all projects
//! and worktrees, hardlink / copy-on-write materialization, fail-open safety
//! gates and garbage collection. Independent of other `openbuild-*` crates.

use std::path::{Path, PathBuf};

/// Handle to a content-addressed object store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cas {
    root: PathBuf,
}

impl Cas {
    /// Creates a handle for a store rooted at `root`.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Returns the root directory of the store.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::Cas;

    #[test]
    fn keeps_root() {
        let cas = Cas::new("cache");

        assert_eq!(cas.root(), Path::new("cache"));
    }
}
