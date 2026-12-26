//! Machine-wide content-addressed storage for OpenBuild.
//!
//! Owns the BLAKE3 action cache (AC) and content-addressed blob store (CAS)
//! shared across projects and Git worktrees, with atomic writes, hardlink
//! materialization (falling back to copy across volumes), and strict fail-open
//! lookup semantics. Independent of other `openbuild-*` crates.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Cursor, Read};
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
#[derive(Debug, Clone)]
pub struct Cas {
    root: PathBuf,
    remote: Option<RemoteCas>,
}

impl Cas {
    /// Creates a handle for a store rooted at `root`.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            remote: None,
        }
    }

    /// Creates a handle that also mirrors to (and fetches from) the
    /// remote cache at `base_url` (see [`RemoteCas`]).
    #[must_use]
    pub fn with_remote(root: impl Into<PathBuf>, base_url: impl Into<String>) -> Self {
        Self {
            root: root.into(),
            remote: Some(RemoteCas::new(base_url)),
        }
    }

    /// Creates a handle honoring `OPENBUILD_REMOTE_CAS`: when the
    /// variable holds an HTTP(S) base URL, a remote cache is attached;
    /// otherwise it is a purely local store.
    #[must_use]
    pub fn with_remote_env(root: impl Into<PathBuf>) -> Self {
        match std::env::var("OPENBUILD_REMOTE_CAS") {
            Ok(url) if !url.trim().is_empty() => Self::with_remote(root, url.trim()),
            _ => Self::new(root),
        }
    }

    /// Whether a remote cache is attached.
    #[must_use]
    pub fn has_remote(&self) -> bool {
        self.remote.is_some()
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
            self.fetch_blob_remote(hash);
        }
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
        fs::write(&temp, &encoded).map_err(|err| CasError::Io {
            path: temp.clone(),
            source: err,
        })?;

        if let Err(err) = fs::rename(&temp, &path) {
            let _ = fs::remove_file(&temp);
            return Err(CasError::Io { path, source: err });
        }

        // Best-effort mirror: a dead remote never fails a local store.
        if let Some(remote) = &self.remote {
            for output in entry.outputs.values() {
                if let Ok(bytes) = fs::read(self.blob_path(&output.hash)) {
                    remote.put_blob(&output.hash, &bytes);
                }
            }
            remote.put_action(action_key, &encoded);
        }

        Ok(())
    }

    /// Loads an action entry if present, valid, and every referenced blob exists.
    ///
    /// Strictly fail-open: corrupt JSON or missing blobs return `None`.
    /// A local miss falls back to the remote cache (when attached),
    /// downloading and hash-verifying the referenced blobs first.
    #[must_use]
    pub fn lookup_action(&self, action_key: &str) -> Option<ActionEntry> {
        if let Some(entry) = self.lookup_action_local(action_key) {
            return Some(entry);
        }
        self.fetch_action_remote(action_key)?;
        self.lookup_action_local(action_key)
    }

    /// Local-only action lookup (no remote fetch).
    fn lookup_action_local(&self, action_key: &str) -> Option<ActionEntry> {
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

    /// Downloads an action record and its blobs from the remote cache,
    /// verifying every blob against its BLAKE3 hash before storing it
    /// locally. Returns the entry on success (fail-open otherwise).
    fn fetch_action_remote(&self, action_key: &str) -> Option<ActionEntry> {
        let remote = self.remote.as_ref()?;
        let bytes = remote.get_action(action_key)?;
        let entry: ActionEntry = serde_json::from_slice(&bytes).ok()?;
        if entry.outputs.is_empty() {
            return None;
        }
        for output in entry.outputs.values() {
            if !self.blob_path(&output.hash).is_file() && !self.fetch_blob_remote(&output.hash) {
                return None;
            }
        }
        // Persist the record locally so later lookups stay offline.
        let path = self.action_path(action_key);
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let temp = path.with_extension(format!("json.tmp{}", std::process::id()));
        if fs::write(&temp, &bytes).is_ok() {
            let _ = fs::rename(&temp, &path);
        }
        Some(entry)
    }

    /// Downloads one blob from the remote cache, verifies its digest and
    /// stores it locally. Returns whether the blob is present afterwards.
    fn fetch_blob_remote(&self, hash: &str) -> bool {
        let Some(remote) = &self.remote else {
            return false;
        };
        let Some(bytes) = remote.get_blob(hash) else {
            return false;
        };
        if hash_bytes(&bytes) != hash {
            return false;
        }
        self.write_blob(hash, &bytes).is_ok()
    }

    /// Atomically stores verified `bytes` as blob `hash` (no-op if present).
    fn write_blob(&self, hash: &str, bytes: &[u8]) -> Result<(), CasError> {
        let destination = self.blob_path(hash);
        if destination.is_file() {
            return Ok(());
        }
        let parent = destination.parent().unwrap_or(&self.root);
        fs::create_dir_all(parent).map_err(|err| CasError::Io {
            path: parent.to_path_buf(),
            source: err,
        })?;
        let temp = temp_path(parent, hash);
        fs::write(&temp, bytes).map_err(|err| CasError::Io {
            path: temp.clone(),
            source: err,
        })?;
        if let Err(err) = fs::rename(&temp, &destination) {
            let _ = fs::remove_file(&temp);
            if destination.is_file() {
                return Ok(());
            }
            return Err(CasError::Io {
                path: destination,
                source: err,
            });
        }
        Ok(())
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

/// Minimal HTTP client + server for a shared remote CAS.
///
/// Wire protocol (any tiny key-value HTTP server can host it, or use
/// [`CasHttpServer`] for a zero-dependency server):
///
/// - `GET /blobs/<blake3-hex>`    → blob bytes (200) or 404
/// - `PUT /blobs/<blake3-hex>`    → store blob bytes (2xx)
/// - `GET /actions/<key>.json`    → [`ActionEntry`] JSON (200) or 404
/// - `PUT /actions/<key>.json`    → store action JSON (2xx)
///
/// Blob payloads are zstd-compressed with an `OBZ1` magic prefix when
/// that makes them smaller (the cold storage tier); raw payloads without
/// the magic are accepted for backwards compatibility.
///
/// Every operation is best-effort: transport errors, 4xx/5xx and digest
/// mismatches all degrade to "miss" so builds never depend on the remote.
///
/// Magic prefix marking a zstd-compressed blob payload in the remote tier.
const COLD_MAGIC: &[u8] = b"OBZ1";
/// Minimum blob size worth compressing for the cold tier.
const COLD_MIN_BYTES: usize = 4096;

/// HTTP client for a shared remote CAS (see the protocol notes above).
#[derive(Debug, Clone)]
pub struct RemoteCas {
    base: String,
    agent: ureq::Agent,
}

impl RemoteCas {
    /// Creates a remote client for `base_url` (`http://` or `https://`,
    /// trailing slashes ignored).
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base: base_url.into().trim_end_matches('/').to_owned(),
            agent: ureq::Agent::new_with_defaults(),
        }
    }

    /// The normalized base URL.
    #[must_use]
    pub fn base(&self) -> &str {
        &self.base
    }

    /// Fetches a blob by hash (transparently decompressing the cold
    /// tier), or `None` on any failure.
    #[must_use]
    pub fn get_blob(&self, hash: &str) -> Option<Vec<u8>> {
        let stored = self.get(&format!("{}/blobs/{hash}", self.base))?;
        decode_cold(&stored)
    }

    /// Uploads a blob under its hash (best-effort), compressing it into
    /// the cold tier when that shrinks the payload.
    pub fn put_blob(&self, hash: &str, bytes: &[u8]) -> bool {
        let stored = encode_cold(bytes);
        self.put(&format!("{}/blobs/{hash}", self.base), &stored)
    }

    /// Fetches an action record's raw JSON bytes, or `None`.
    #[must_use]
    pub fn get_action(&self, action_key: &str) -> Option<Vec<u8>> {
        self.get(&format!("{}/actions/{action_key}.json", self.base))
    }

    /// Uploads an action record's raw JSON bytes (best-effort).
    pub fn put_action(&self, action_key: &str, bytes: &[u8]) -> bool {
        self.put(&format!("{}/actions/{action_key}.json", self.base), bytes)
    }

    fn get(&self, url: &str) -> Option<Vec<u8>> {
        let mut response = self
            .agent
            .get(url)
            .config()
            .http_status_as_error(false)
            .build()
            .call()
            .ok()?;
        if response.status() != 200 {
            return None;
        }
        response.body_mut().read_to_vec().ok()
    }

    fn put(&self, url: &str, bytes: &[u8]) -> bool {
        let response = self
            .agent
            .put(url)
            .config()
            .http_status_as_error(false)
            .build()
            .send(bytes);
        match response {
            Ok(response) => (200..300).contains(&response.status().as_u16()),
            Err(_) => false,
        }
    }
}

/// Encodes a blob for the cold tier: zstd frames behind [`COLD_MAGIC`]
/// when compression wins, the raw bytes otherwise.
fn encode_cold(bytes: &[u8]) -> Vec<u8> {
    if bytes.len() < COLD_MIN_BYTES {
        return bytes.to_vec();
    }
    let Ok(mut compressed) = zstd::stream::encode_all(Cursor::new(bytes), 3) else {
        return bytes.to_vec();
    };
    if compressed.len() + COLD_MAGIC.len() >= bytes.len() {
        return bytes.to_vec();
    }
    let mut stored = Vec::with_capacity(COLD_MAGIC.len() + compressed.len());
    stored.extend_from_slice(COLD_MAGIC);
    stored.append(&mut compressed);
    stored
}

/// Decodes a remote blob payload: zstd-decompresses cold-tier frames,
/// passes raw payloads through unchanged, `None` when corrupt.
fn decode_cold(stored: &[u8]) -> Option<Vec<u8>> {
    if let Some(frame) = stored.strip_prefix(COLD_MAGIC) {
        zstd::stream::decode_all(Cursor::new(frame)).ok()
    } else {
        Some(stored.to_vec())
    }
}

/// Sequential single-threaded HTTP server hosting the remote-CAS layout
/// (`blobs/<hash>`, `actions/<key>.json`) under a root directory. Intended
/// for team LAN / CI use; front it with a real reverse proxy for anything
/// bigger.
pub struct CasHttpServer {
    listener: std::net::TcpListener,
    root: PathBuf,
}

impl CasHttpServer {
    /// Binds `addr` (for example `127.0.0.1:7878` or `0.0.0.0:7878`),
    /// returning the server and the bound local address.
    pub fn bind(
        root: impl Into<PathBuf>,
        addr: &str,
    ) -> Result<(Self, std::net::SocketAddr), CasError> {
        let listener = std::net::TcpListener::bind(addr).map_err(|err| CasError::Io {
            path: PathBuf::from(addr),
            source: err,
        })?;
        let local = listener.local_addr().map_err(|err| CasError::Io {
            path: PathBuf::from(addr),
            source: err,
        })?;
        Ok((
            Self {
                listener,
                root: root.into(),
            },
            local,
        ))
    }

    /// Serves requests until the listener errors or the process exits.
    pub fn run(&self) {
        for stream in self.listener.incoming() {
            let Ok(stream) = stream else {
                continue;
            };
            handle_connection(stream, &self.root);
        }
    }
}

/// Handles one HTTP/1.1 request (GET/HEAD/PUT) and closes the connection.
fn handle_connection(mut stream: std::net::TcpStream, root: &Path) {
    use std::io::{BufRead, BufReader};

    let Ok(clone) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(clone);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() {
        return;
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        respond(&mut stream, 400, b"bad request");
        return;
    }
    let (method, target) = (parts[0], parts[1]);

    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if line == "\r\n" || line == "\n" || line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body).is_err() {
        respond(&mut stream, 400, b"bad body");
        return;
    }

    let Some(relative) = cas_relative_path(target) else {
        respond(&mut stream, 404, b"not found");
        return;
    };
    let path = root.join(&relative);

    match method {
        "GET" | "HEAD" => match fs::read(&path) {
            Ok(bytes) => {
                if method == "HEAD" {
                    respond_head(&mut stream, 200, bytes.len());
                } else {
                    respond(&mut stream, 200, &bytes);
                }
            }
            Err(_) => respond(&mut stream, 404, b"not found"),
        },
        "PUT" => {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let temp = path.with_extension(format!("tmp{}", std::process::id()));
            let stored = fs::write(&temp, &body).and_then(|()| fs::rename(&temp, &path));
            if stored.is_ok() {
                respond(&mut stream, 201, b"created");
            } else {
                let _ = fs::remove_file(&temp);
                respond(&mut stream, 500, b"store failed");
            }
        }
        _ => respond(&mut stream, 405, b"method not allowed"),
    }
}

/// Maps a request target to a safe relative path (`blobs/<hash>` or
/// `actions/<key>.json`), rejecting traversal and odd names.
fn cas_relative_path(target: &str) -> Option<PathBuf> {
    let clean = target.split('?').next()?;
    let (kind, name) = clean.strip_prefix('/')?.split_once('/')?;
    let valid_name = |name: &str| {
        !name.is_empty()
            && name.len() <= 128
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            && !name.contains("..")
    };
    match kind {
        "blobs" if valid_name(name) && !name.contains('.') => {
            Some(PathBuf::from("blobs").join(name))
        }
        #[allow(clippy::case_sensitive_file_extension_comparisons)]
        // names are protocol-generated, lowercase by construction
        "actions" if valid_name(name) && name.ends_with(".json") => {
            Some(PathBuf::from("actions").join(name))
        }
        _ => None,
    }
}

fn respond(stream: &mut std::net::TcpStream, status: u16, body: &[u8]) {
    use std::io::Write;
    let reason = http_reason(status);
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn respond_head(stream: &mut std::net::TcpStream, status: u16, len: usize) {
    use std::io::Write;
    let reason = http_reason(status);
    let head =
        format!("HTTP/1.1 {status} {reason}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.flush();
}

fn http_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Internal Server Error",
    }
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

    #[test]
    fn remote_cas_roundtrips_actions_between_stores() {
        use super::{Cas, CasHttpServer};

        let server_root = tempdir().expect("server root");
        let (server, addr) = CasHttpServer::bind(server_root.path(), "127.0.0.1:0").expect("bind");
        std::thread::spawn(move || server.run());
        let base = format!("http://{addr}");

        let producer_dir = tempdir().expect("producer dir");
        let output = producer_dir.path().join("out.rlib");
        let payload: Vec<u8> = b"remote-blob-bytes ".repeat(512);
        fs::write(&output, &payload).expect("output");
        let producer = Cas::with_remote(producer_dir.path().join("cas"), &base);
        let key = "a".repeat(64);
        producer
            .put_action(&key, &[("link", &output)])
            .expect("put mirrors to remote");

        // The remote tier stores the blob zstd-compressed (cold tier).
        let blob_hash = hash_bytes(&payload);
        let stored =
            fs::read(server_root.path().join("blobs").join(&blob_hash)).expect("remote blob file");
        assert!(stored.starts_with(super::COLD_MAGIC), "cold magic prefix");
        assert!(
            stored.len() < payload.len() / 4,
            "compressed {} -> {}",
            payload.len(),
            stored.len()
        );

        let consumer_dir = tempdir().expect("consumer dir");
        let consumer = Cas::with_remote(consumer_dir.path().join("cas"), &base);
        assert!(consumer.has_remote());
        let restored_to = consumer_dir.path().join("restored");
        fs::create_dir_all(&restored_to).expect("restored dir");
        let restored = consumer
            .restore_action(&key, &restored_to)
            .expect("restore")
            .expect("remote action found");
        let path = restored.get("link").expect("link output");
        assert_eq!(fs::read(path).expect("bytes"), payload);

        // A dead remote degrades to a plain miss, never an error.
        let offline = Cas::with_remote(consumer_dir.path().join("cas2"), "http://127.0.0.1:1");
        assert!(offline.lookup_action(&key).is_none());
    }

    #[test]
    fn cold_tier_roundtrips_and_falls_back_to_raw() {
        use super::{COLD_MAGIC, decode_cold, encode_cold};

        // Small payloads stay raw (no magic), decoding passes them through.
        let small = b"tiny";
        assert_eq!(encode_cold(small), small);
        assert_eq!(decode_cold(small).expect("raw decode"), small);

        // Large compressible payloads shrink behind the magic prefix.
        let big: Vec<u8> = b"compressible ".repeat(1024);
        let stored = encode_cold(&big);
        assert!(stored.starts_with(COLD_MAGIC));
        assert!(stored.len() < big.len() / 4);
        assert_eq!(decode_cold(&stored).expect("cold decode"), big);

        // Corrupt cold frames degrade to a miss, never a panic.
        let mut corrupt = COLD_MAGIC.to_vec();
        corrupt.extend_from_slice(b"not a zstd frame");
        assert_eq!(decode_cold(&corrupt), None);
    }

    #[test]
    fn cas_relative_path_rejects_traversal() {
        use super::cas_relative_path;

        assert!(cas_relative_path("/blobs/abc123").is_some());
        assert!(cas_relative_path("/actions/key.json").is_some());
        assert!(cas_relative_path("/blobs/../secret").is_none());
        assert!(cas_relative_path("/blobs/%2e%2e").is_none());
        assert!(cas_relative_path("/etc/passwd").is_none());
        assert!(cas_relative_path("/actions/noext").is_none());
    }
}
