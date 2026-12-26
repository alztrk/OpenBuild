//! Machine-wide content-addressed storage for OpenBuild.
//!
//! Owns the BLAKE3 action cache (AC) and content-addressed blob store (CAS)
//! shared across projects and Git worktrees, with atomic writes, hardlink
//! materialization (falling back to copy across volumes), and strict fail-open
//! lookup semantics. Independent of other `openbuild-*` crates.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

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

/// Policy controlling garbage collection of the global AC/CAS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GcPolicy {
    /// Maximum total bytes of retained blobs (default: 15 GiB).
    pub max_size_bytes: u64,
    /// Optional maximum age for action cache entries since last modification.
    pub max_age: Option<Duration>,
    /// When `true`, report what would be removed without deleting anything.
    pub dry_run: bool,
}

impl Default for GcPolicy {
    fn default() -> Self {
        Self {
            max_size_bytes: 15 * 1024 * 1024 * 1024,
            max_age: None,
            dry_run: false,
        }
    }
}

/// Summary of a garbage-collection pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GcReport {
    /// Action cache entries removed (or selected in dry-run mode).
    pub removed_actions: usize,
    /// Blob files removed (or selected in dry-run mode).
    pub removed_blobs: usize,
    /// Stale temporary files removed (or selected in dry-run mode).
    pub removed_temp_files: usize,
    /// Total bytes freed (or selected in dry-run mode).
    pub freed_bytes: u64,
    /// Total bytes still retained across live blobs.
    pub retained_bytes: u64,
}

struct AcRecord {
    path: PathBuf,
    modified: SystemTime,
    hashes: Vec<String>,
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

    /// Garbage-collects stale action cache entries, orphan blobs, and leftover
    /// temporary files according to `policy`.
    pub fn gc(&self, policy: GcPolicy) -> Result<GcReport, CasError> {
        let now = SystemTime::now();
        let mut report = GcReport::default();

        let (blob_sizes, blob_paths) =
            scan_blobs(&self.root.join("cas"), now, policy.dry_run, &mut report);

        // Scan AC entries and remove corrupt, expired, or dangling ones first.
        let mut live_actions: Vec<AcRecord> = Vec::new();
        let ac_dir = self.root.join("ac");
        if ac_dir.is_dir() {
            for file in walk_files(&ac_dir) {
                let Some(name) = file.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if name.starts_with(".tmp-") {
                    maybe_remove_temp(&file, now, policy.dry_run, &mut report);
                    continue;
                }
                let Ok(meta) = fs::metadata(&file) else {
                    continue;
                };
                let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                let expired = policy.max_age.is_some_and(|max_age| {
                    now.duration_since(modified).unwrap_or_default() > max_age
                });

                let entry = fs::read(&file)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<ActionEntry>(&bytes).ok());

                let Some(entry) = entry else {
                    remove_action_file(&file, meta.len(), policy.dry_run, &mut report);
                    continue;
                };

                let all_present = !entry.outputs.is_empty()
                    && entry
                        .outputs
                        .values()
                        .all(|output| blob_sizes.contains_key(&output.hash));

                if expired || !all_present {
                    remove_action_file(&file, meta.len(), policy.dry_run, &mut report);
                    continue;
                }

                let hashes: Vec<String> = entry
                    .outputs
                    .values()
                    .map(|output| output.hash.clone())
                    .collect();
                live_actions.push(AcRecord {
                    path: file,
                    modified,
                    hashes,
                });
            }
        }

        // 3. Enforce max_size_bytes by evicting oldest AC entries first.
        live_actions.sort_by_key(|record| record.modified);
        let mut ref_counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut referenced_bytes = 0u64;
        for record in &live_actions {
            for hash in &record.hashes {
                let count = ref_counts.entry(hash.clone()).or_default();
                if *count == 0 {
                    referenced_bytes =
                        referenced_bytes.saturating_add(blob_sizes.get(hash).copied().unwrap_or(0));
                }
                *count += 1;
            }
        }

        for record in &live_actions {
            if referenced_bytes <= policy.max_size_bytes {
                break;
            }
            let size = fs::metadata(&record.path).map_or(0, |meta| meta.len());
            remove_action_file(&record.path, size, policy.dry_run, &mut report);
            for hash in &record.hashes {
                if let Some(count) = ref_counts.get_mut(hash) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        referenced_bytes = referenced_bytes
                            .saturating_sub(blob_sizes.get(hash).copied().unwrap_or(0));
                    }
                }
            }
        }

        // 4. Delete unreferenced (orphan) blobs.
        let retained: BTreeSet<&str> = ref_counts
            .iter()
            .filter(|&(_, &count)| count > 0)
            .map(|(hash, _)| hash.as_str())
            .collect();

        for (hash, path) in &blob_paths {
            let size = blob_sizes.get(hash).copied().unwrap_or(0);
            if retained.contains(hash.as_str()) {
                report.retained_bytes = report.retained_bytes.saturating_add(size);
            } else {
                if !policy.dry_run {
                    let _ = fs::remove_file(path);
                }
                report.removed_blobs += 1;
                report.freed_bytes = report.freed_bytes.saturating_add(size);
            }
        }

        Ok(report)
    }
}

fn scan_blobs(
    cas_dir: &Path,
    now: SystemTime,
    dry_run: bool,
    report: &mut GcReport,
) -> (BTreeMap<String, u64>, BTreeMap<String, PathBuf>) {
    let mut blob_sizes = BTreeMap::new();
    let mut blob_paths = BTreeMap::new();
    if cas_dir.is_dir() {
        for file in walk_files(cas_dir) {
            let Some(name) = file.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with(".tmp-") {
                maybe_remove_temp(&file, now, dry_run, report);
                continue;
            }
            let size = fs::metadata(&file).map_or(0, |meta| meta.len());
            blob_sizes.insert(name.to_owned(), size);
            blob_paths.insert(name.to_owned(), file);
        }
    }
    (blob_sizes, blob_paths)
}

fn walk_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if let Ok(file_type) = entry.file_type() {
                if file_type.is_dir() {
                    stack.push(path);
                } else if file_type.is_file() {
                    files.push(path);
                }
            }
        }
    }
    files
}

fn maybe_remove_temp(path: &Path, now: SystemTime, dry_run: bool, report: &mut GcReport) {
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    if now.duration_since(modified).unwrap_or_default() > Duration::from_secs(3600) {
        if !dry_run {
            let _ = fs::remove_file(path);
        }
        report.removed_temp_files += 1;
        report.freed_bytes = report.freed_bytes.saturating_add(meta.len());
    }
}

fn remove_action_file(path: &Path, size: u64, dry_run: bool, report: &mut GcReport) {
    if !dry_run {
        let _ = fs::remove_file(path);
    }
    report.removed_actions += 1;
    report.freed_bytes = report.freed_bytes.saturating_add(size);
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

/// Tries a copy-on-write reflink of `source` onto `destination`
/// (Linux `FICLONE`, macOS `clonefile`); on filesystems without reflink
/// support (and on Windows, where hardlinks already give the same
/// zero-copy win on NTFS) this returns `false` and the caller falls back
/// to hardlink/copy.
#[cfg(target_os = "linux")]
fn reflink_file(source: &Path, destination: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    /// `FICLONE` ioctl: clone the source file's extents onto the target.
    const FICLONE: libc::c_ulong = 0x4004_9409;

    let (Ok(src_c), Ok(dst_c)) = (
        CString::new(source.as_os_str().as_bytes()),
        CString::new(destination.as_os_str().as_bytes()),
    ) else {
        return false;
    };
    // SAFETY: NUL-free C strings borrowed for the syscall duration; fds are
    // closed on every path and a failed clone removes the partial target.
    unsafe {
        let src_fd = libc::open(src_c.as_ptr(), libc::O_RDONLY);
        if src_fd < 0 {
            return false;
        }
        let dst_fd = libc::open(
            dst_c.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
            0o644,
        );
        if dst_fd < 0 {
            libc::close(src_fd);
            return false;
        }
        let cloned = libc::ioctl(dst_fd, FICLONE, src_fd) == 0;
        libc::close(dst_fd);
        libc::close(src_fd);
        if !cloned {
            let _ = fs::remove_file(destination);
        }
        cloned
    }
}

#[cfg(target_os = "macos")]
fn reflink_file(source: &Path, destination: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let (Ok(src_c), Ok(dst_c)) = (
        CString::new(source.as_os_str().as_bytes()),
        CString::new(destination.as_os_str().as_bytes()),
    ) else {
        return false;
    };
    // SAFETY: NUL-free C strings borrowed for the syscall duration; a
    // failed clone may leave a partial target, which is removed.
    let cloned = unsafe { libc::clonefile(src_c.as_ptr(), dst_c.as_ptr(), 0) == 0 };
    if !cloned {
        let _ = fs::remove_file(destination);
    }
    cloned
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn reflink_file(_source: &Path, _destination: &Path) -> bool {
    false
}

fn link_or_copy(source: &Path, destination: &Path) -> Result<(), CasError> {
    if destination.exists() {
        let _ = fs::remove_file(destination);
    }
    if reflink_file(source, destination) {
        return Ok(());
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

    #[test]
    fn gc_removes_orphans_and_respects_size_budget_and_dry_run() {
        let dir = tempdir().expect("temp dir");
        let cas = Cas::new(dir.path().join("cas-root"));

        let first = dir.path().join("first.rlib");
        let second = dir.path().join("second.rlib");
        fs::write(&first, vec![b'a'; 100]).expect("write first");
        fs::write(&second, vec![b'b'; 120]).expect("write second");

        let key1 = hash_bytes(b"action-1");
        let key2 = hash_bytes(b"action-2");
        cas.put_action(&key1, &[("link", &first)]).expect("put 1");
        // Ensure distinct mtimes on filesystems with coarse resolution.
        std::thread::sleep(std::time::Duration::from_millis(20));
        cas.put_action(&key2, &[("link", &second)]).expect("put 2");

        // Store an orphan blob with no AC entry.
        let orphan = dir.path().join("orphan.bin");
        fs::write(&orphan, vec![b'z'; 50]).expect("write orphan");
        let orphan_hash = cas.store_file(&orphan).expect("store orphan");

        let dry = cas
            .gc(super::GcPolicy {
                max_size_bytes: 130,
                max_age: None,
                dry_run: true,
            })
            .expect("dry run");
        assert_eq!(dry.removed_actions, 1);
        assert_eq!(dry.removed_blobs, 2);
        assert_eq!(dry.retained_bytes, 120);
        assert!(
            cas.blob_path(&orphan_hash).is_file(),
            "dry-run deletes nothing"
        );

        let real = cas
            .gc(super::GcPolicy {
                max_size_bytes: 130,
                max_age: None,
                dry_run: false,
            })
            .expect("gc");
        assert_eq!(real.removed_actions, 1);
        assert_eq!(real.removed_blobs, 2);
        assert_eq!(real.retained_bytes, 120);
        assert!(cas.lookup_action(&key1).is_none());
        assert!(cas.lookup_action(&key2).is_some());
        assert!(!cas.blob_path(&orphan_hash).is_file());
    }
}
