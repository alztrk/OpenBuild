//! The immutable, content-addressed source pool.
//!
//! Crates are stored under `<root>/<sha256>/` where `<sha256>` is the checksum
//! of the original `.crate` archive. There is no global lock: writers stage
//! into a temporary directory inside the pool and publish with an atomic
//! rename, so concurrent processes either win the rename or observe a
//! complete directory.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::PkgError;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// An immutable source pool of extracted crates, addressed by checksum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcePool {
    root: PathBuf,
}

impl SourcePool {
    /// Opens (creating if needed) a pool rooted at `root`.
    pub fn new(root: impl Into<PathBuf>) -> Result<Self, PkgError> {
        let root = root.into();
        fs::create_dir_all(&root).map_err(|source| PkgError::Io {
            path: root.clone(),
            source,
        })?;

        Ok(Self { root })
    }

    /// Root directory of the pool.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the directory holding the sources for `checksum`, if present.
    #[must_use]
    pub fn lookup(&self, checksum: &str) -> Option<PathBuf> {
        let path = self.root.join(checksum);
        path.is_dir().then_some(path)
    }

    /// Creates a staging directory inside the pool (same filesystem, so the
    /// final rename is atomic).
    pub fn staging_dir(&self) -> Result<PathBuf, PkgError> {
        let path = self.root.join(format!(
            ".tmp-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).map_err(|source| PkgError::Io {
            path: path.clone(),
            source,
        })?;

        Ok(path)
    }

    /// Publishes already-extracted sources under `checksum`.
    ///
    /// `staging` must live on the same filesystem as the pool. If another
    /// process published the same checksum first, its copy wins and `staging`
    /// is discarded.
    pub fn insert_extracted(&self, checksum: &str, staging: &Path) -> Result<PathBuf, PkgError> {
        let destination = self.root.join(checksum);

        if destination.is_dir() {
            let _ = fs::remove_dir_all(staging);
            return Ok(destination);
        }

        match fs::rename(staging, &destination) {
            Ok(()) => Ok(destination),
            Err(_) if destination.is_dir() => {
                // Lost the race against another process: its copy is complete.
                let _ = fs::remove_dir_all(staging);
                Ok(destination)
            }
            Err(source) => Err(PkgError::Io {
                path: destination,
                source,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::SourcePool;

    #[test]
    fn publishes_staged_sources_atomically() {
        let dir = tempdir().expect("temp dir");
        let pool = SourcePool::new(dir.path().join("src")).expect("pool");

        let staging = pool.staging_dir().expect("staging");
        fs::write(staging.join("lib.rs"), "pub fn demo() {}").expect("write");

        let stored = pool
            .insert_extracted("abc123", &staging)
            .expect("publishes");

        assert_eq!(stored, pool.root().join("abc123"));
        assert!(stored.join("lib.rs").is_file());
        assert!(!staging.exists(), "staging is renamed into place");
        assert_eq!(pool.lookup("abc123"), Some(stored));
        assert_eq!(pool.lookup("missing"), None);
    }

    #[test]
    fn keeps_the_first_writer_when_racing() {
        let dir = tempdir().expect("temp dir");
        let pool = SourcePool::new(dir.path().join("src")).expect("pool");

        let first = pool.staging_dir().expect("staging");
        fs::write(first.join("marker"), "first").expect("write");
        pool.insert_extracted("abc123", &first).expect("publishes");

        let second = pool.staging_dir().expect("staging");
        fs::write(second.join("marker"), "second").expect("write");
        let stored = pool
            .insert_extracted("abc123", &second)
            .expect("idempotent");

        assert_eq!(
            fs::read_to_string(stored.join("marker")).expect("read"),
            "first"
        );
        assert!(!second.exists());
    }
}
