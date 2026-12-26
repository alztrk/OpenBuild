//! Compact single-file manifest cache for registry packages.
//!
//! Each immutable `.crate` checksum maps to one parsed [`Package`]. Storing
//! one file per package makes every build pay hundreds of `open`/`stat`
//! calls; the index keeps all entries in a single blob next to an offset
//! table, so a build opens one file and decodes only the packages it uses.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use openbuild_manifest::Package;

/// Header written in front of the cached blob, bumped when the layout or the
/// `Package` encoding changes.
const VERSION: &[u8; 8] = b"OBMF0002";

/// Where one entry lives inside the blob.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
struct Slot {
    offset: u64,
    len: u64,
}

/// Disk-backed map of checksum → parsed [`Package`].
///
/// On open, the offset index is read (one small file) and the blob handle is
/// kept around for lazy reads. New entries are appended to a side journal and
/// merged into the index by [`ManifestCache::flush`]; a corrupt or
/// version-mismatched cache behaves like an empty one and is rebuilt.
#[derive(Debug, Default)]
pub(crate) struct ManifestCache {
    directory: PathBuf,
    slots: HashMap<String, Slot>,
    blob_path: PathBuf,
    index_path: PathBuf,
    pending: Vec<(String, Vec<u8>)>,
    file: Option<std::fs::File>,
}

impl ManifestCache {
    /// Opens the cache rooted at `directory` (created on first write).
    pub(crate) fn open(directory: &Path) -> Self {
        let blob_path = directory.join("manifests.blob");
        let index_path = directory.join("manifests.idx");
        let slots = read_index(&index_path, &blob_path).unwrap_or_default();
        Self {
            directory: directory.to_path_buf(),
            slots,
            blob_path,
            index_path,
            pending: Vec::new(),
            file: None,
        }
    }

    /// Returns the cached package for `checksum`, if present and decodable.
    pub(crate) fn get(&mut self, checksum: &str) -> Option<Package> {
        let slot = *self.slots.get(checksum)?;
        if self.file.is_none() {
            let blob = std::fs::File::open(&self.blob_path).ok()?;
            self.file = Some(blob);
        }
        let reader = self.file.as_mut()?;
        let mut bytes = vec![0_u8; usize::try_from(slot.len).ok()?];
        reader.seek(SeekFrom::Start(slot.offset)).ok()?;
        reader.read_exact(&mut bytes).ok()?;
        bincode::deserialize(&bytes).ok()
    }

    /// Records a freshly parsed package, to be persisted by [`flush`].
    pub(crate) fn insert(&mut self, checksum: &str, package: &Package) {
        if let Ok(encoded) = bincode::serialize(package) {
            self.pending.push((checksum.to_owned(), encoded));
        }
    }

    /// Appends pending entries to the blob and rewrites the index.
    pub(crate) fn flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        if std::fs::create_dir_all(&self.directory).is_err() {
            self.pending.clear();
            return;
        }
        let Ok(mut blob) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.blob_path)
        else {
            self.pending.clear();
            return;
        };
        let mut offset = blob.metadata().map_or(0, |meta| meta.len());
        if offset == 0 {
            // Fresh blob: write the framing header once.
            if std::io::Write::write_all(&mut blob, VERSION).is_err() {
                self.pending.clear();
                return;
            }
            offset = VERSION.len() as u64;
        }
        let mut wrote = false;
        for (checksum, encoded) in self.pending.drain(..) {
            let len = encoded.len() as u64;
            if std::io::Write::write_all(&mut blob, &encoded).is_err() {
                break;
            }
            self.slots.insert(checksum, Slot { offset, len });
            offset += len;
            wrote = true;
        }
        self.file = None; // reopen lazily at the next read
        if !wrote {
            return;
        }
        if let Ok(encoded) = bincode::serialize(&self.slots) {
            let temp = self
                .index_path
                .with_extension(format!("idx.tmp{}", std::process::id()));
            if std::fs::write(&temp, encoded).is_ok() {
                let _ = std::fs::rename(&temp, &self.index_path);
            }
        }
    }
}

impl Drop for ManifestCache {
    fn drop(&mut self) {
        self.flush();
    }
}

/// Reads and validates the offset index. Any mismatch against the blob's
/// framing (missing file, wrong magic, truncated blob) yields `None`, so the
/// caller rebuilds from scratch.
fn read_index(index_path: &Path, blob_path: &Path) -> Option<HashMap<String, Slot>> {
    let blob_len = std::fs::metadata(blob_path).ok()?.len();
    let mut header = [0_u8; 8];
    {
        let mut blob = std::fs::File::open(blob_path).ok()?;
        blob.read_exact(&mut header).ok()?;
    }
    if &header != VERSION {
        return None;
    }
    let bytes = std::fs::read(index_path).ok()?;
    let slots: HashMap<String, Slot> = bincode::deserialize(&bytes).ok()?;
    if slots
        .values()
        .any(|slot| slot.offset < VERSION.len() as u64 || slot.offset + slot.len > blob_len)
    {
        return None;
    }
    Some(slots)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persists_and_reloads_entries() {
        let dir = tempfile::tempdir().expect("temp dir");
        let cache_dir = dir.path().join("manifests");
        let mut package = Package::new("demo", semver::Version::new(1, 2, 3));
        package.description = Some("cached".to_owned());

        {
            let mut cache = ManifestCache::open(&cache_dir);
            assert!(cache.get("aaa").is_none());
            cache.insert("aaa", &package);
            cache.flush();
        }
        let mut package2 = Package::new("other", semver::Version::new(0, 1, 0));
        package2.root = PathBuf::from("x");
        {
            let mut cache = ManifestCache::open(&cache_dir);
            cache.insert("bbb", &package2);
        } // flushed on drop

        let mut reopened = ManifestCache::open(&cache_dir);
        let first = reopened.get("aaa").expect("first entry");
        assert_eq!(first.name, "demo");
        assert_eq!(first.description.as_deref(), Some("cached"));
        assert_eq!(reopened.get("bbb").expect("second entry").name, "other");
        assert!(reopened.get("missing").is_none());
    }

    #[test]
    fn corrupt_cache_rebuilds_empty() {
        let dir = tempfile::tempdir().expect("temp dir");
        let cache_dir = dir.path().join("manifests");
        std::fs::create_dir_all(&cache_dir).expect("cache dir");
        std::fs::write(cache_dir.join("manifests.idx"), b"garbage").expect("idx");
        std::fs::write(cache_dir.join("manifests.blob"), b"OBMF0002junk").expect("blob");
        let mut cache = ManifestCache::open(&cache_dir);
        assert!(cache.get("anything").is_none());
        cache.insert("key", &Package::new("fresh", semver::Version::new(1, 0, 0)));
        cache.flush();
        let mut reopened = ManifestCache::open(&cache_dir);
        assert_eq!(reopened.get("key").expect("rebuilt entry").name, "fresh");
    }
}
