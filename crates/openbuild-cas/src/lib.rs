//! Machine-wide content-addressed storage for OpenBuild.
//!
//! Owns the BLAKE3 action cache (AC) and content-addressed blob store (CAS)
//! shared across projects and Git worktrees, with atomic writes, hardlink
//! materialization (falling back to copy across volumes), and strict fail-open
//! lookup semantics. Independent of other `openbuild-*` crates.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use thiserror::Error;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Errors produced by CAS/AC operations.
#[derive(Debug, Error)]
pub enum CasError {
    /// A filesystem operation failed.
    #[error("CAS filesystem error at `{path}`: {source}")]
    Io {
        /// Path that failed.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },
    /// Action cache metadata could not be serialized.
    #[error("CAS metadata serialization error: {0}")]
    Serialize(#[from] serde_json::Error),
}

/// An action cache entry mapping logical output names to BLAKE3 blob hashes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionEntry {
    /// Stored output blobs keyed by logical name (for example `"link"` or `"meta"`).
    pub outputs: BTreeMap<String, StoredOutput>,
}

/// A single output file recorded in an [`ActionEntry`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredOutput {
    /// Original file name produced by the compiler.
    pub file_name: String,
    /// BLAKE3 hex digest of the file contents.
    pub hash: String,
}

/// Computes the BLAKE3 hex digest of a byte slice.
#[must_use]
pub fn hash_bytes(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Computes the BLAKE3 hex digest of a file using streaming reads.
pub fn hash_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0u8; 64 * 1024];

    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }

    Ok(hasher.finalize().to_hex().to_string())
}

/// Handle to a content-addressed object store and action cache.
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

    /// Returns the filesystem path of a content-addressed blob.
    #[must_use]
    pub fn blob_path(&self, hash: &str) -> PathBuf {
        let shard = shard_prefix(hash);
        self.root.join("cas").join(shard).join(hash)
    }

    /// Returns the filesystem path of an action cache entry.
    #[must_use]
    pub fn action_path(&self, action_key: &str) -> PathBuf {
        let shard = shard_prefix(action_key);
        self.root
            .join("ac")
            .join(shard)
            .join(format!("{action_key}.json"))
    }

    /// Stores `source` in the CAS and returns its BLAKE3 hex digest.
    ///
    /// Publishing is atomic and lock-free: concurrent writers race on rename
    /// and keep whichever complete blob lands first.
    pub fn store_file(&self, source: &Path) -> Result<String, CasError> {
        let hash = hash_file(source).map_err(|source_err| CasError::Io {
            path: source.to_path_buf(),
            source: source_err,
        })?;
        let destination = self.blob_path(&hash);
        if destination.is_file() {
            return Ok(hash);
        }

        let parent = destination.parent().unwrap_or(&self.root);
        fs::create_dir_all(parent).map_err(|err| CasError::Io {
            path: parent.to_path_buf(),
            source: err,
        })?;

        let temp = temp_path(parent, &hash);
        link_or_copy(source, &temp)?;

        match fs::rename(&temp, &destination) {
            Ok(()) => Ok(hash),
            Err(_) if destination.is_file() => {
                let _ = fs::remove_file(&temp);
                Ok(hash)
            }
            Err(err) => {
                let _ = fs::remove_file(&temp);
                Err(CasError::Io {
                    path: destination,
                    source: err,
                })
            }
        }
    }

    /// Materializes the blob identified by `hash` at `destination`.
    ///
    /// Uses hardlinks when possible and falls back to copying across volumes.
    /// Returns `Ok(false)` if the blob is missing (fail-open).
    pub fn materialize_file(&self, hash: &str, destination: &Path) -> Result<bool, CasError> {
        let blob = self.blob_path(hash);
        if !blob.is_file() {
            return Ok(false);
        }

        let parent = destination.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|err| CasError::Io {
            path: parent.to_path_buf(),
            source: err,
        })?;

        let temp = temp_path(parent, hash);
        link_or_copy(&blob, &temp)?;

        if let Err(err) = fs::rename(&temp, destination) {
            let _ = fs::remove_file(&temp);
            return Err(CasError::Io {
                path: destination.to_path_buf(),
                source: err,
            });
        }

        Ok(true)
    }

    /// Records a completed action's outputs in the CAS and AC.
    pub fn put_action(&self, action_key: &str, outputs: &[(&str, &Path)]) -> Result<(), CasError> {
        let mut stored = BTreeMap::new();
        for &(logical_name, path) in outputs {
            let file_name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let hash = self.store_file(path)?;
            stored.insert(logical_name.to_owned(), StoredOutput { file_name, hash });
        }

        let entry = ActionEntry { outputs: stored };
        let path = self.action_path(action_key);
        let parent = path.parent().unwrap_or(&self.root);
        fs::create_dir_all(parent).map_err(|err| CasError::Io {
            path: parent.to_path_buf(),
            source: err,
        })?;

        let encoded = serde_json::to_vec(&entry)?;
        let temp = temp_path(parent, action_key);
        fs::write(&temp, encoded).map_err(|err| CasError::Io {
            path: temp.clone(),
            source: err,
        })?;

        if let Err(err) = fs::rename(&temp, &path) {
            let _ = fs::remove_file(&temp);
            return Err(CasError::Io { path, source: err });
        }

        Ok(())
    }

    /// Loads an action entry if present, valid, and every referenced blob exists.
    ///
    /// Strictly fail-open: corrupt JSON or missing blobs return `None`.
    #[must_use]
    pub fn lookup_action(&self, action_key: &str) -> Option<ActionEntry> {
        let bytes = fs::read(self.action_path(action_key)).ok()?;
        let entry: ActionEntry = serde_json::from_slice(&bytes).ok()?;
        if entry.outputs.is_empty() {
            return None;
        }
        for output in entry.outputs.values() {
            if !self.blob_path(&output.hash).is_file() {
                return None;
            }
        }
        Some(entry)
    }

    /// Restores every output of `action_key` into `destination_dir`.
    ///
    /// Returns `Ok(Some(restored))` mapping logical output name to its
    /// materialized path, or `Ok(None)` when missing/corrupt (fail-open).
    pub fn restore_action(
        &self,
        action_key: &str,
        destination_dir: &Path,
    ) -> Result<Option<BTreeMap<String, PathBuf>>, CasError> {
        let Some(entry) = self.lookup_action(action_key) else {
            return Ok(None);
        };

        let mut restored = BTreeMap::new();
        for (logical_name, output) in &entry.outputs {
            if output.file_name.is_empty() {
                return Ok(None);
            }
            let target = destination_dir.join(&output.file_name);
            if !self.materialize_file(&output.hash, &target)? {
                return Ok(None);
            }
            restored.insert(logical_name.clone(), target);
        }

        Ok(Some(restored))
    }
}

fn shard_prefix(hex: &str) -> &str {
    if hex.len() >= 2 { &hex[..2] } else { "00" }
}

fn temp_path(parent: &Path, stem: &str) -> PathBuf {
    let prefix = if stem.len() > 16 { &stem[..16] } else { stem };
    parent.join(format!(
        ".tmp-{prefix}-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ))
}

fn link_or_copy(source: &Path, destination: &Path) -> Result<(), CasError> {
    if destination.exists() {
        let _ = fs::remove_file(destination);
    }
    if fs::hard_link(source, destination).is_ok() {
        return Ok(());
    }
    fs::copy(source, destination).map_err(|err| CasError::Io {
        path: destination.to_path_buf(),
        source: err,
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use tempfile::tempdir;

    use super::{Cas, hash_bytes, hash_file};

    #[test]
    fn keeps_root() {
        let cas = Cas::new("cache");
        assert_eq!(cas.root(), Path::new("cache"));
    }

    #[test]
    fn stores_and_materializes_action_outputs() {
        let dir = tempdir().expect("temp dir");
        let cas = Cas::new(dir.path().join("cas-root"));
        let src_dir = dir.path().join("proj-a");
        let dst_dir = dir.path().join("proj-b");
        fs::create_dir_all(&src_dir).expect("src dir");

        let rlib = src_dir.join("libdemo-1234.rlib");
        let rmeta = src_dir.join("libdemo-1234.rmeta");
        fs::write(&rlib, b"rlib-contents").expect("write rlib");
        fs::write(&rmeta, b"rmeta-contents").expect("write rmeta");

        let action_key = hash_bytes(b"demo-action-key");
        cas.put_action(&action_key, &[("link", &rlib), ("meta", &rmeta)])
            .expect("put action");

        let restored = cas
            .restore_action(&action_key, &dst_dir)
            .expect("restore ok")
            .expect("action hit");

        assert_eq!(
            fs::read(restored.get("link").expect("link path")).expect("read rlib"),
            b"rlib-contents"
        );
        assert_eq!(
            fs::read(restored.get("meta").expect("meta path")).expect("read rmeta"),
            b"rmeta-contents"
        );
    }

    #[test]
    fn fails_open_when_blob_is_missing_or_corrupt() {
        let dir = tempdir().expect("temp dir");
        let cas = Cas::new(dir.path().join("cas-root"));
        let src = dir.path().join("libdemo.rlib");
        fs::write(&src, b"data").expect("write");

        let key = hash_bytes(b"action");
        let hash = hash_file(&src).expect("hash");
        cas.put_action(&key, &[("link", &src)]).expect("put");

        // Remove the blob behind the AC entry's back.
        fs::remove_file(cas.blob_path(&hash)).expect("remove blob");
        assert!(cas.lookup_action(&key).is_none());
        assert!(
            cas.restore_action(&key, &dir.path().join("out"))
                .expect("fail open")
                .is_none()
        );
    }

    #[test]
    fn fails_open_on_corrupt_action_json() {
        let dir = tempdir().expect("temp dir");
        let cas = Cas::new(dir.path().join("cas-root"));
        let key = hash_bytes(b"bad-json");
        let path = cas.action_path(&key);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(&path, b"{not json").expect("write corrupt");

        assert!(cas.lookup_action(&key).is_none());
    }
}
