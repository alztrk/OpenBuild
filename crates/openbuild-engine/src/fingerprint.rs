//! Deterministic BLAKE3 unit hashing, `dep-info` parsing, per-build hash
//! memoization and freshness tracking.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use blake3::Hasher;
use openbuild_buildscript::BuildScriptOutput;
use serde::{Deserialize, Serialize};

use crate::profile::ProfileSettings;
use crate::{CrateType, Unit};

/// Length (in hex chars) of the short unit hash passed to `-C metadata` and
/// `-C extra-filename`.
const SHORT_HASH_LEN: usize = 16;

/// Persisted identity + hash of a file, so unchanged files are not re-read
/// and re-hashed on the next build.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedHash {
    len: u64,
    modified: Option<u64>,
    hash: String,
}

#[derive(Debug, Default)]
struct HashState {
    /// Path → (len, modified-nanos, hash); the stamp guards the memo so a
    /// file modified mid-build is never served a stale hash.
    entries: HashMap<PathBuf, (u64, Option<u64>, String)>,
    persisted: HashMap<String, PersistedHash>,
}

/// Per-build memoization cache for file and directory content hashes, with
/// optional disk backing that survives across builds.
#[derive(Debug, Default)]
pub(crate) struct HashCache {
    state: Mutex<HashState>,
    disk_path: Option<PathBuf>,
    dirty: AtomicBool,
}

impl HashCache {
    /// Creates a cache backed by `path`; entries are tagged with the file's
    /// length and mtime so modified files are always re-hashed.
    pub(crate) fn with_disk(path: &Path) -> Self {
        let persisted = fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<HashMap<String, PersistedHash>>(&bytes).ok())
            .unwrap_or_default();
        Self {
            state: Mutex::new(HashState {
                entries: HashMap::new(),
                persisted,
            }),
            disk_path: Some(path.to_path_buf()),
            dirty: AtomicBool::new(false),
        }
    }

    /// Returns the cached BLAKE3 hash of `path`, computing it on first access.
    pub(crate) fn hash_path(&self, path: &Path) -> io::Result<String> {
        let key = path.to_string_lossy().into_owned();
        let stamp = FileStamp::of(path).filter(|stamp| stamp.modified.is_some());
        {
            let state = self.state.lock().expect("hash cache");
            if let Some((len, modified, existing)) = state.entries.get(path)
                && (stamp.is_none()
                    || stamp
                        .as_ref()
                        .is_some_and(|s| s.len == *len && s.modified == *modified))
            {
                return Ok(existing.clone());
            }
            if let Some(stamp) = &stamp
                && let Some(persisted) = state.persisted.get(&key)
                && persisted.len == stamp.len
                && persisted.modified == stamp.modified
            {
                return Ok(persisted.hash.clone());
            }
        }
        let computed = hash_path(path)?;
        {
            let mut state = self.state.lock().expect("hash cache");
            state.entries.insert(
                path.to_path_buf(),
                (
                    stamp.as_ref().map_or(0, |s| s.len),
                    stamp.as_ref().and_then(|s| s.modified),
                    computed.clone(),
                ),
            );
            if let Some(stamp) = stamp {
                state.persisted.insert(
                    key,
                    PersistedHash {
                        len: stamp.len,
                        modified: stamp.modified,
                        hash: computed.clone(),
                    },
                );
                self.dirty.store(true, Ordering::Relaxed);
            }
        }
        Ok(computed)
    }

    /// Writes the disk-backed entries when the cache changed.
    pub(crate) fn save(&self) {
        let Some(path) = &self.disk_path else {
            return;
        };
        if !self.dirty.swap(false, Ordering::Relaxed) {
            return;
        }
        let encoded = serde_json::to_vec(&self.state.lock().expect("hash cache").persisted);
        let Ok(encoded) = encoded else {
            return;
        };
        let temp = path.with_extension(format!("json.tmp{}", std::process::id()));
        if fs::write(&temp, encoded).is_ok() {
            let _ = fs::rename(&temp, path);
        }
    }
}

/// Persisted freshness record for a compiled unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UnitFingerprint {
    /// Combined hash of flags, toolchain, features, dependencies and build
    /// script inputs.
    pub(crate) config_hash: String,
    /// BLAKE3 digest of every source file reported by `rustc`'s `.d` dep-info file.
    pub(crate) inputs: BTreeMap<String, String>,
    /// Length and modification time of each input, used to skip re-hashing
    /// files that did not change. Missing entries simply fall back to hashing.
    #[serde(default)]
    pub(crate) input_stamps: BTreeMap<String, FileStamp>,
    /// Output artifacts that must still exist on disk.
    pub(crate) artifacts: Vec<String>,
    /// Saved build script output when `unit` is a `BuildScript`.
    pub(crate) script_output: Option<SavedBuildScriptOutput>,
    /// Watched environment variables from `rerun-if-env-changed` (name -> value).
    pub(crate) watched_env: BTreeMap<String, Option<String>>,
    /// Watched paths from `rerun-if-changed` (path -> BLAKE3 or directory marker).
    pub(crate) watched_paths: BTreeMap<String, String>,
}

/// Cheap identity of a file, used to avoid re-hashing unchanged inputs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileStamp {
    /// Length in bytes.
    pub(crate) len: u64,
    /// Modification time in nanoseconds since the Unix epoch, when available.
    pub(crate) modified: Option<u64>,
}

impl FileStamp {
    /// Reads the stamp of `path`, or `None` when it is not a readable file.
    fn of(path: &Path) -> Option<Self> {
        let metadata = fs::metadata(path).ok()?;
        if !metadata.is_file() {
            return None;
        }
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|duration| u64::try_from(duration.as_nanos()).ok());

        Some(Self {
            len: metadata.len(),
            modified,
        })
    }

    /// Whether `path` still looks like the file this stamp was taken from.
    fn matches(&self, path: &Path) -> bool {
        Self::of(path).as_ref() == Some(self)
    }
}

/// Stamps every file in `inputs`.
pub(crate) fn input_stamps(inputs: &BTreeMap<String, String>) -> BTreeMap<String, FileStamp> {
    inputs
        .keys()
        .filter_map(|path| FileStamp::of(Path::new(path)).map(|stamp| (path.clone(), stamp)))
        .collect()
}

/// Serializable mirror of [`BuildScriptOutput`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SavedBuildScriptOutput {
    pub(crate) cfgs: Vec<String>,
    pub(crate) check_cfgs: Vec<String>,
    pub(crate) env: Vec<(String, String)>,
    pub(crate) link_libs: Vec<String>,
    pub(crate) link_search: Vec<String>,
    pub(crate) rerun_if_changed: Vec<String>,
    pub(crate) rerun_if_env_changed: Vec<String>,
    pub(crate) warnings: Vec<String>,
    #[serde(default)]
    pub(crate) metadata: Vec<(String, String)>,
}

impl From<&BuildScriptOutput> for SavedBuildScriptOutput {
    fn from(output: &BuildScriptOutput) -> Self {
        Self {
            cfgs: output.cfgs.clone(),
            check_cfgs: output.check_cfgs.clone(),
            env: output.env.clone(),
            link_libs: output.link_libs.clone(),
            link_search: output.link_search.clone(),
            rerun_if_changed: output.rerun_if_changed.clone(),
            rerun_if_env_changed: output.rerun_if_env_changed.clone(),
            warnings: output.warnings.clone(),
            metadata: output.metadata.clone(),
        }
    }
}

impl From<SavedBuildScriptOutput> for BuildScriptOutput {
    fn from(saved: SavedBuildScriptOutput) -> Self {
        Self {
            cfgs: saved.cfgs,
            check_cfgs: saved.check_cfgs,
            env: saved.env,
            link_libs: saved.link_libs,
            link_search: saved.link_search,
            rerun_if_changed: saved.rerun_if_changed,
            rerun_if_env_changed: saved.rerun_if_env_changed,
            warnings: saved.warnings,
            metadata: saved.metadata,
        }
    }
}

/// Computes a stable short hex hash identifying a compilation unit.
///
/// Paths are normalized relative to `package_root` so identical registry
/// crates produce the exact same hash across projects, worktrees and homes.
pub(crate) fn compute_unit_hash(
    unit: &Unit,
    profile: &ProfileSettings,
    rustflags: &[String],
    rustc_wrapper: Option<&str>,
    toolchain_fingerprint: &str,
    dep_hashes: &[String],
    mode_tag: &str,
) -> String {
    let mut hasher = Hasher::new();
    update_str(&mut hasher, mode_tag);
    update_str(&mut hasher, &unit.package.name);
    update_str(
        &mut hasher,
        &unit
            .package
            .version
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default(),
    );
    update_str(&mut hasher, unit.package.source.as_deref().unwrap_or(""));
    update_str(&mut hasher, &unit.crate_name);
    update_str(&mut hasher, crate_type_tag(unit.crate_type));
    // The same package can compile once per graph (target vs build
    // override); the profile settings distinguish most cases, but two
    // contexts must never share an artifact even if they match.
    update_str(
        &mut hasher,
        if unit.in_build_graph {
            "build-graph"
        } else {
            "target-graph"
        },
    );
    update_str(
        &mut hasher,
        if unit.is_proc_macro_source {
            "proc-macro-source"
        } else {
            ""
        },
    );
    update_str(&mut hasher, unit.edition.as_str());
    let relative_src = unit
        .src_path
        .strip_prefix(&unit.package_root)
        .unwrap_or(&unit.src_path);
    update_str(
        &mut hasher,
        &relative_src.to_string_lossy().replace('\\', "/"),
    );
    update_str(&mut hasher, &profile.fingerprint_string());
    update_str(&mut hasher, toolchain_fingerprint);
    update_str(&mut hasher, &unit.features.len().to_string());
    for feature in &unit.features {
        update_str(&mut hasher, feature);
    }
    update_str(&mut hasher, &rustflags.len().to_string());
    for flag in rustflags {
        update_str(&mut hasher, flag);
    }
    update_str(&mut hasher, rustc_wrapper.unwrap_or(""));
    for dep_hash in dep_hashes {
        update_str(&mut hasher, dep_hash);
    }

    hasher.finalize().to_hex()[..SHORT_HASH_LEN].to_owned()
}

/// Computes the global CAS action cache key for a unit.
///
/// `source_id` is the content identity of the package sources (the registry
/// archive checksum, or a hash of the source tree for local and Git
/// packages), so editing a local source always changes the key. `script_hash`
/// covers the output of the package's build script when it has one.
pub(crate) fn compute_cas_action_key(
    unit_hash: &str,
    source_id: &str,
    dep_cas_keys: &[Option<String>],
    script_hash: Option<&str>,
) -> String {
    let mut hasher = Hasher::new();
    // v3: the engine now embeds LLVM bitcode (`-C embed-bitcode=yes`) into LTO
    // units so the final link can consume it. Earlier actions were cached
    // without bitcode, so bump the action-key version to invalidate them.
    update_str(&mut hasher, "openbuild-ac-v3");
    update_str(&mut hasher, unit_hash);
    update_str(&mut hasher, source_id);
    for dep in dep_cas_keys {
        update_str(&mut hasher, dep.as_deref().unwrap_or("local"));
    }
    if let Some(script) = script_hash {
        update_str(&mut hasher, "script");
        update_str(&mut hasher, script);
    }
    hasher.finalize().to_hex().to_string()
}

/// Hashes everything in a build script's output that can affect dependents.
pub(crate) fn script_output_hash(script: &BuildScriptOutput) -> String {
    let mut hasher = Hasher::new();
    update_str(&mut hasher, "openbuild-script-v1");
    for cfg in &script.cfgs {
        update_str(&mut hasher, "cfg");
        update_str(&mut hasher, cfg);
    }
    for check in &script.check_cfgs {
        update_str(&mut hasher, "check-cfg");
        update_str(&mut hasher, check);
    }
    for (name, value) in &script.env {
        update_str(&mut hasher, "env");
        update_str(&mut hasher, name);
        update_str(&mut hasher, value);
    }
    for (name, value) in &script.metadata {
        update_str(&mut hasher, "metadata");
        update_str(&mut hasher, name);
        update_str(&mut hasher, value);
    }
    for library in &script.link_libs {
        update_str(&mut hasher, "link-lib");
        update_str(&mut hasher, library);
    }
    for search in &script.link_search {
        update_str(&mut hasher, "link-search");
        update_str(&mut hasher, search);
    }
    hasher.finalize().to_hex().to_string()
}

/// Persisted listing of one package source tree: every directory and file
/// with its (length, mtime) stamp and, for files, the content hash. Lets
/// [`SourceListStore::source_hash`] verify an unchanged tree with stats
/// only — no directory recursion or re-reading file contents.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SourceList {
    /// Relative dir path → (len, modified-nanos).
    dirs: BTreeMap<String, (u64, Option<u64>)>,
    /// Relative file path → (len, modified-nanos, content hash).
    files: BTreeMap<String, (u64, Option<u64>, String)>,
}

/// Disk-backed store of [`SourceList`]s keyed by package root, written
/// next to the fingerprints so unchanged trees skip the source walk.
#[derive(Debug, Default)]
pub(crate) struct SourceListStore {
    path: Option<PathBuf>,
    lists: BTreeMap<String, SourceList>,
    dirty: bool,
}

impl SourceListStore {
    /// Loads lists persisted at `path` (empty when missing/corrupt).
    pub(crate) fn with_disk(path: &Path) -> Self {
        let lists = fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            path: Some(path.to_path_buf()),
            lists,
            dirty: false,
        }
    }

    /// Every known file path mapped to its recorded `(len, modified)` stamp.
    ///
    /// The listings were just refreshed while computing source identities, so
    /// freshness checks can reuse these stamps instead of re-statting each
    /// workspace file a second time in the same build.
    pub(crate) fn file_stamps(&self) -> FileStamps {
        let mut stamps = BTreeMap::new();
        for (root, list) in &self.lists {
            let root = Path::new(root);
            for (rel, &(len, modified, _)) in &list.files {
                let full = root.join(rel);
                stamps.insert(full.to_string_lossy().into_owned(), (len, modified));
            }
        }
        stamps
    }

    /// Writes changed lists back (atomic via a temp sibling).
    pub(crate) fn save(&mut self) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        let Some(path) = &self.path else {
            return;
        };
        let Ok(encoded) = serde_json::to_vec(&self.lists) else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let temp = path.with_extension(format!("json.tmp{}", std::process::id()));
        if fs::write(&temp, encoded).is_ok() {
            let _ = fs::rename(&temp, path);
        }
    }

    /// Content identity of the package tree at `root`.
    ///
    /// Fast path: every recorded directory stamp still matches (so no
    /// file was added/removed/renamed) and every file stamp matches
    /// (unchanged files keep their recorded hash; changed files are
    /// re-hashed). Any structural mismatch rebuilds the listing.
    pub(crate) fn source_hash(&mut self, root: &Path, cache: &HashCache) -> io::Result<String> {
        let key = root.to_string_lossy().into_owned();
        if let Some(list) = self.lists.get_mut(&key)
            && Self::dirs_match(root, list)
        {
            let mut changed = false;
            let mut rebuild = false;
            for (rel, entry) in &mut list.files {
                let full = root.join(rel);
                match FileStamp::of(&full) {
                    Some(stamp) if stamp.len == entry.0 && stamp.modified == entry.1 => {}
                    Some(stamp) => {
                        entry.2 = cache.hash_path(&full)?;
                        entry.0 = stamp.len;
                        entry.1 = stamp.modified;
                        changed = true;
                    }
                    None => {
                        rebuild = true;
                        break;
                    }
                }
            }
            if !rebuild {
                if changed {
                    self.dirty = true;
                }
                return Ok(Self::aggregate(list));
            }
        }
        let list = Self::collect(root, cache)?;
        let hash = Self::aggregate(&list);
        self.lists.insert(key, list);
        self.dirty = true;
        Ok(hash)
    }

    fn dirs_match(root: &Path, list: &SourceList) -> bool {
        list.dirs.iter().all(|(rel, &(len, modified))| {
            dir_stamp(&root.join(rel))
                .is_some_and(|(live_len, live_mod)| live_len == len && live_mod == modified)
        })
    }

    fn aggregate(list: &SourceList) -> String {
        let mut hasher = Hasher::new();
        update_str(&mut hasher, "openbuild-source-v2");
        for (rel, (_, _, hash)) in &list.files {
            update_str(&mut hasher, rel);
            update_str(&mut hasher, hash);
        }
        hasher.finalize().to_hex().to_string()
    }

    /// Walks the tree once, recording stamps and content hashes.
    fn collect(root: &Path, cache: &HashCache) -> io::Result<SourceList> {
        fn walk(
            root: &Path,
            directory: &Path,
            list: &mut SourceList,
            cache: &HashCache,
        ) -> io::Result<()> {
            let relative_of = |path: &Path| {
                path.strip_prefix(root)
                    .unwrap_or(path)
                    .to_string_lossy()
                    .replace('\\', "/")
            };
            if let Some(stamp) = dir_stamp(directory) {
                list.dirs.insert(relative_of(directory), stamp);
            }
            let mut entries: Vec<PathBuf> = fs::read_dir(directory)?
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .collect();
            entries.sort();
            for path in entries {
                let name = path
                    .file_name()
                    .and_then(std::ffi::OsStr::to_str)
                    .unwrap_or_default();
                if path.is_dir() {
                    if matches!(name, "target" | ".git" | ".openbuild") {
                        continue;
                    }
                    walk(root, &path, list, cache)?;
                } else if path.is_file() {
                    let stamp = FileStamp::of(&path);
                    let hash = cache.hash_path(&path)?;
                    list.files.insert(
                        relative_of(&path),
                        (
                            stamp.as_ref().map_or(0, |s| s.len),
                            stamp.and_then(|s| s.modified),
                            hash,
                        ),
                    );
                }
            }
            Ok(())
        }

        let mut list = SourceList {
            dirs: BTreeMap::new(),
            files: BTreeMap::new(),
        };
        walk(root, root, &mut list, cache)?;
        Ok(list)
    }
}

fn dir_stamp(path: &Path) -> Option<(u64, Option<u64>)> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_dir() {
        return None;
    }
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|duration| u64::try_from(duration.as_nanos()).ok());
    Some((metadata.len(), modified))
}

/// Extracts the 64-char hex archive checksum when `package_root` lives inside
/// the content-addressed source pool (`.../<sha256>`).
#[cfg(test)]
pub(crate) fn pool_checksum_for_root(package_root: &Path) -> Option<String> {
    let name = package_root.file_name()?.to_str()?;
    (name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit())).then(|| name.to_owned())
}

/// Content identity of an immutable fetched tree that `path` lives in.
///
/// Registry sources live under `.../src/<sha256>/...` and pinned Git
/// checkouts under `.../git/checkouts/<sha256>/...`; in both cases the
/// 64-char digest (archive checksum or `url#revision` hash) already pins the
/// tree contents, so callers can reuse it instead of re-hashing files.
pub(crate) fn fetch_root_identity(path: &Path) -> Option<String> {
    let components: Vec<&str> = path
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .collect();
    for (position, name) in components.iter().enumerate() {
        if name.len() != 64 || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let Some(parent) = position.checked_sub(1).and_then(|i| components.get(i)) else {
            continue;
        };
        match *parent {
            "src" => return Some(format!("registry:{name}")),
            "checkouts" => return Some(format!("git:{name}")),
            _ => {}
        }
    }
    None
}

/// Computes the combined configuration hash used for up-to-date checks.
pub(crate) fn compute_config_hash(
    unit_hash: &str,
    script: Option<&BuildScriptOutput>,
    dep_config_hashes: &[String],
) -> String {
    let mut hasher = Hasher::new();
    update_str(&mut hasher, unit_hash);
    if let Some(script) = script {
        for cfg in &script.cfgs {
            update_str(&mut hasher, "cfg");
            update_str(&mut hasher, cfg);
        }
        for check in &script.check_cfgs {
            update_str(&mut hasher, "check-cfg");
            update_str(&mut hasher, check);
        }
        for (name, value) in &script.env {
            update_str(&mut hasher, "env");
            update_str(&mut hasher, name);
            update_str(&mut hasher, value);
        }
        for lib in &script.link_libs {
            update_str(&mut hasher, "link-lib");
            update_str(&mut hasher, lib);
        }
        for search in &script.link_search {
            update_str(&mut hasher, "link-search");
            update_str(&mut hasher, search);
        }
        for (key, value) in &script.metadata {
            update_str(&mut hasher, "meta");
            update_str(&mut hasher, key);
            update_str(&mut hasher, value);
        }
    }
    for dep in dep_config_hashes {
        update_str(&mut hasher, "dep");
        update_str(&mut hasher, dep);
    }

    hasher.finalize().to_hex().to_string()
}

/// Parses a `rustc` `.d` dep-info file and returns the unique input file paths.
pub(crate) fn parse_dep_info(contents: &str) -> Vec<PathBuf> {
    let mut paths: BTreeSet<PathBuf> = BTreeSet::new();

    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((_target, rest)) = split_dep_line(trimmed) else {
            continue;
        };

        let mut current = String::new();
        let mut chars = rest.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                if let Some(&next) = chars.peek()
                    && matches!(next, ' ' | '\\' | '#' | ':')
                {
                    current.push(chars.next().unwrap_or(ch));
                    continue;
                }
                current.push(ch);
            } else if ch.is_whitespace() {
                if !current.is_empty() {
                    paths.insert(PathBuf::from(std::mem::take(&mut current)));
                }
            } else {
                current.push(ch);
            }
        }
        if !current.is_empty() {
            paths.insert(PathBuf::from(current));
        }
    }

    paths.into_iter().collect()
}

/// Splits a makefile-style dependency line while ignoring Windows drive colons.
fn split_dep_line(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    let mut index = 0;

    while index < bytes.len() {
        if bytes[index] == b':' {
            let after_colon = bytes.get(index + 1).copied();
            if after_colon == Some(b' ') || after_colon == Some(b'\t') || after_colon.is_none() {
                return Some((&line[..index], line[index + 1..].trim()));
            }
        }
        index += 1;
    }

    None
}

/// Returns `true` when every input path recorded in `inputs` lives inside
/// `package_root` (required before publishing an artifact into the global CAS).
pub(crate) fn inputs_confined_to_root(inputs: &BTreeMap<String, String>, roots: &[&Path]) -> bool {
    let roots: Vec<PathBuf> = roots.iter().map(|root| absolute_path(root)).collect();

    !inputs.is_empty()
        && inputs.keys().all(|path| {
            let path = absolute_path(Path::new(path));
            roots.iter().any(|root| path.starts_with(root))
        })
}

/// Makes `path` absolute and drops `.` components without touching the
/// filesystem.
fn absolute_path(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Hashes every input file referenced by `dep_info_path`.
///
/// Relative entries are resolved against `package_root`: rustc records
/// the crate root as it was passed, and local crates are compiled with
/// a path relative to their package root, never to the process working
/// directory.
pub(crate) fn hash_inputs(
    dep_info_path: &Path,
    fallback_src: &Path,
    package_root: &Path,
    cache: &HashCache,
) -> BTreeMap<String, String> {
    let mut inputs = BTreeMap::new();
    let paths = fs::read_to_string(dep_info_path)
        .ok()
        .map(|text| parse_dep_info(&text))
        .unwrap_or_default();

    let candidates = if paths.is_empty() {
        vec![fallback_src.to_path_buf()]
    } else {
        paths
    };

    for path in candidates {
        let resolved = if path.is_absolute() {
            path
        } else {
            package_root.join(path)
        };
        if let Ok(hash) = cache.hash_path(&resolved) {
            inputs.insert(resolved.to_string_lossy().into_owned(), hash);
        }
    }

    inputs
}

/// Hashes a file's contents using BLAKE3, or records a missing/directory marker.
pub(crate) fn hash_path(path: &Path) -> io::Result<String> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok("missing".to_owned()),
        Err(error) => return Err(error),
    };

    if metadata.is_dir() {
        let mut hasher = Hasher::new();
        update_str(&mut hasher, "dir");
        let mut entries: Vec<_> = fs::read_dir(path)?.filter_map(Result::ok).collect();
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            update_str(&mut hasher, &entry.file_name().to_string_lossy());
            if let Ok(entry_meta) = entry.metadata() {
                update_str(&mut hasher, &entry_meta.len().to_string());
                if let Ok(modified) = entry_meta.modified()
                    && let Ok(duration) = modified.duration_since(std::time::UNIX_EPOCH)
                {
                    update_str(&mut hasher, &duration.as_nanos().to_string());
                }
            }
        }
        return Ok(hasher.finalize().to_hex().to_string());
    }

    openbuild_cas::hash_file(path)
}

/// Captures `rerun-if-changed` and `rerun-if-env-changed` state for a build script.
pub(crate) fn snapshot_build_script_watches(
    package_root: &Path,
    output: &BuildScriptOutput,
    cache: &HashCache,
) -> (BTreeMap<String, String>, BTreeMap<String, Option<String>>) {
    let mut watched_paths = BTreeMap::new();
    for raw in &output.rerun_if_changed {
        let resolved = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            package_root.join(raw)
        };
        let hash = cache
            .hash_path(&resolved)
            .unwrap_or_else(|_| "error".to_owned());
        watched_paths.insert(raw.clone(), hash);
    }

    let mut watched_env = BTreeMap::new();
    for name in &output.rerun_if_env_changed {
        watched_env.insert(name.clone(), std::env::var(name).ok());
    }

    (watched_paths, watched_env)
}

/// Loads a previously stored fingerprint, returning `None` on missing or corrupt data.
pub(crate) fn load_fingerprint(path: &Path) -> Option<UnitFingerprint> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Name of the single fingerprint index file stored next to the legacy
/// per-unit `*.json` fingerprints.
const FINGERPRINT_INDEX_NAME: &str = "fingerprints.json";

/// In-memory view of every unit fingerprint in one `.fingerprint` directory.
///
/// Loading 400+ small JSON files on a no-op build costs far more than reading
/// one index file, so fingerprints are kept in a single JSON map keyed by
/// file name. Legacy per-unit files are still read as a fallback (and never
/// written again), so a target directory produced by an older OpenBuild keeps
/// its cache hits.
pub(crate) struct FingerprintStore {
    index_path: PathBuf,
    dir: PathBuf,
    entries: std::cell::RefCell<Option<BTreeMap<String, UnitFingerprint>>>,
    dirty: std::cell::Cell<bool>,
}

impl FingerprintStore {
    /// Opens a store backed by `dir/fingerprints.json`.
    pub(crate) fn new(dir: &Path) -> Self {
        Self {
            index_path: dir.join(FINGERPRINT_INDEX_NAME),
            dir: dir.to_path_buf(),
            entries: std::cell::RefCell::new(None),
            dirty: std::cell::Cell::new(false),
        }
    }

    fn load(&self) -> std::cell::RefMut<'_, BTreeMap<String, UnitFingerprint>> {
        let mut slot = self.entries.borrow_mut();
        if slot.is_none() {
            let loaded = fs::read(&self.index_path)
                .ok()
                .and_then(|bytes| {
                    serde_json::from_slice::<BTreeMap<String, UnitFingerprint>>(&bytes).ok()
                })
                .unwrap_or_default();
            *slot = Some(loaded);
        }
        std::cell::RefMut::map(slot, |entries| entries.as_mut().expect("initialized above"))
    }

    /// Looks up the fingerprint saved for `path` (normally
    /// `<fp_dir>/<crate>-<hash>.json`).
    pub(crate) fn get(&self, path: &Path) -> Option<UnitFingerprint> {
        let Some(name) = path.file_name().and_then(std::ffi::OsStr::to_str) else {
            return load_fingerprint(path);
        };
        if let Some(found) = self.load().get(name) {
            return Some(found.clone());
        }
        // Legacy layout: one JSON file per unit. Adopt it into the index so
        // later saves keep it alive and the file is not read again.
        let legacy = load_fingerprint(&self.dir.join(name))?;
        self.load().insert(name.to_owned(), legacy.clone());
        self.dirty.set(true);
        Some(legacy)
    }

    /// Stores `fingerprint` for `path` in memory; [`Self::flush`] persists it.
    pub(crate) fn insert(&self, path: &Path, fingerprint: UnitFingerprint) {
        let Some(name) = path.file_name().and_then(std::ffi::OsStr::to_str) else {
            return;
        };
        self.load().insert(name.to_owned(), fingerprint);
        self.dirty.set(true);
    }

    /// Drops entries whose file name is not in `keep`, bounding the index to
    /// the units of the latest build.
    pub(crate) fn retain(&self, keep: &BTreeSet<String>) {
        let mut entries = self.load();
        let before = entries.len();
        entries.retain(|name, _| keep.contains(name));
        if entries.len() != before {
            self.dirty.set(true);
        }
    }

    /// Writes the index atomically when anything changed, and removes the
    /// legacy per-unit files that have been folded into it.
    pub(crate) fn flush(&self) {
        if !self.dirty.replace(false) {
            return;
        }
        let entries = self.load();
        let encoded = match serde_json::to_vec(&*entries) {
            Ok(encoded) => encoded,
            Err(error) => {
                eprintln!("warning: failed to encode fingerprints: {error}");
                return;
            }
        };
        let temp = self
            .index_path
            .with_extension(format!("json.tmp.{}", std::process::id()));
        let written = fs::write(&temp, encoded).and_then(|()| fs::rename(&temp, &self.index_path));
        if let Err(error) = written {
            eprintln!(
                "warning: failed to persist fingerprints `{}`: {error}",
                self.index_path.display()
            );
            return;
        }
        // The index is authoritative now; stale per-unit files are only
        // consulted when the index has no entry for a unit.
        if let Ok(dir) = fs::read_dir(&self.dir) {
            for entry in dir.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "json")
                    && entry.file_name() != FINGERPRINT_INDEX_NAME
                    && entries.contains_key(&entry.file_name().to_string_lossy().into_owned())
                {
                    let _ = fs::remove_file(path);
                }
            }
        }
    }
}

/// Persists a fingerprint atomically to `path`.
#[cfg(test)]
pub(crate) fn save_fingerprint(path: &Path, fingerprint: &UnitFingerprint) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let encoded = serde_json::to_vec(fingerprint)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    fs::write(&temp, encoded)?;
    fs::rename(&temp, path)?;
    Ok(())
}

/// Known file stamps (`path -> (len, modified)`) collected from source
/// listings, shared with freshness checks to avoid duplicate stats.
pub(crate) type FileStamps = BTreeMap<String, (u64, Option<u64>)>;

/// Lazily cached directory listings used to verify that a fingerprint's
/// artifacts still exist. A warm build checks hundreds of artifacts that all
/// live in `deps/`; one directory read replaces hundreds of individual
/// `stat` calls, and the listing is refreshed the first time an artifact is
/// not found (so a just-rebuilt sibling is still observed).
#[derive(Default)]
pub(crate) struct ArtifactIndex {
    dirs: std::cell::RefCell<BTreeMap<PathBuf, BTreeSet<String>>>,
}

impl ArtifactIndex {
    fn exists(&self, path: &Path) -> bool {
        let Some(parent) = path.parent() else {
            return path.is_file();
        };
        let Some(name) = path.file_name().and_then(std::ffi::OsStr::to_str) else {
            return path.is_file();
        };
        if self
            .dirs
            .borrow()
            .get(parent)
            .is_some_and(|entries| entries.contains(name))
        {
            return true;
        }
        // Cache miss: read the directory once. If the entry is present the
        // cached listing covers all remaining artifacts in the same folder;
        // if it is absent, re-stat directly so fail-open behavior is unchanged.
        let entries: BTreeSet<String> = fs::read_dir(parent)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter_map(|entry| entry.file_name().into_string().ok())
                    .collect()
            })
            .unwrap_or_default();
        let found = entries.contains(name);
        self.dirs.borrow_mut().insert(parent.to_path_buf(), entries);
        if found { true } else { path.is_file() }
    }
}

/// Checks whether a cached unit fingerprint still matches the current workspace state.
///
/// Follows fail-open semantics: any missing file, mismatched hash or unreadable
/// input returns `false` so the unit is safely rebuilt.
pub(crate) fn is_fresh(
    saved: &UnitFingerprint,
    expected_config_hash: &str,
    package_root: &Path,
    cache: &HashCache,
    artifacts: &ArtifactIndex,
    known_stamps: &FileStamps,
) -> bool {
    if saved.config_hash != expected_config_hash {
        return false;
    }

    if saved.artifacts.is_empty() || saved.inputs.is_empty() {
        return false;
    }

    if !saved
        .artifacts
        .iter()
        .all(|artifact| artifacts.exists(Path::new(artifact)))
    {
        return false;
    }

    // Registry sources and Git checkouts live under immutable,
    // checksum/revision-addressed roots (`.../src/<sha256>/...` and
    // `.../git/checkouts/<sha256>/...`): once the checksum or revision is in
    // the package identity, the files below cannot change without a different
    // root path, so their recorded hashes need no per-file stat. Workspace
    // files, build outputs and `OUT_DIR` reads are still verified.
    let immutable_root = fetch_root_identity(package_root).map(|_| package_root);

    for (path, expected_hash) in &saved.inputs {
        let file = Path::new(path);
        if immutable_root.is_some_and(|root| file.starts_with(root)) {
            continue;
        }
        let saved_stamp = saved.input_stamps.get(path);
        if saved_stamp.is_some_and(|stamp| stamp.matches(file)) {
            continue;
        }
        // Reuse the stamp recorded by the source listing refreshed earlier in
        // this build: it describes the same file on disk, so no second stat.
        if let (Some(stamp), Some(&(len, modified))) = (saved_stamp, known_stamps.get(path))
            && stamp.len == len
            && stamp.modified == modified
        {
            continue;
        }
        let Ok(actual_hash) = cache.hash_path(file) else {
            return false;
        };
        if &actual_hash != expected_hash {
            return false;
        }
    }

    for (name, expected_value) in &saved.watched_env {
        if std::env::var(name).ok().as_ref() != expected_value.as_ref() {
            return false;
        }
    }

    for (raw, expected_hash) in &saved.watched_paths {
        let resolved = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            package_root.join(raw)
        };
        let Ok(actual_hash) = cache.hash_path(&resolved) else {
            return false;
        };
        if &actual_hash != expected_hash {
            return false;
        }
    }

    true
}

fn crate_type_tag(crate_type: CrateType) -> &'static str {
    match crate_type {
        CrateType::Lib => "lib",
        CrateType::ProcMacro => "proc-macro",
        CrateType::Bin => "bin",
        CrateType::BuildScript => "build-script",
        CrateType::Test => "test",
    }
}

fn update_str(hasher: &mut Hasher, value: &str) {
    let len = (value.len() as u64).to_le_bytes();
    hasher.update(&len);
    hasher.update(value.as_bytes());
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;

    use tempfile::tempdir;

    use super::{
        ArtifactIndex, FINGERPRINT_INDEX_NAME, FingerprintStore, HashCache, UnitFingerprint,
        fetch_root_identity, hash_inputs, hash_path, inputs_confined_to_root, is_fresh,
        load_fingerprint, parse_dep_info, pool_checksum_for_root, save_fingerprint,
    };
    use std::collections::BTreeSet;

    #[test]
    fn parses_windows_and_unix_dep_info() {
        let sample = "\
C:\\proj\\target\\debug\\app.exe: C:\\proj\\src\\main.rs C:\\proj\\src\\my\\ file.rs\n\
/tmp/libdemo.rlib: /tmp/src/lib.rs\n\
\n\
C:\\proj\\src\\main.rs:\n";

        let paths = parse_dep_info(sample);
        let strings: Vec<String> = paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();

        assert!(
            strings.contains(&r"C:\proj\src\main.rs".to_owned()),
            "{strings:?}"
        );
        assert!(
            strings.contains(&r"C:\proj\src\my file.rs".to_owned()),
            "{strings:?}"
        );
        assert!(
            strings.contains(&"/tmp/src/lib.rs".to_owned()),
            "{strings:?}"
        );
    }

    #[test]
    fn resolves_relative_dep_info_against_package_root() {
        let dir = tempdir().expect("temp dir");
        let src = dir.path().join("src").join("main.rs");
        fs::create_dir_all(src.parent().expect("parent")).expect("src dir");
        fs::write(&src, "fn main() {}").expect("write src");
        let dep = dir.path().join("app.d");
        fs::write(&dep, "out/app.exe: src/main.rs\n").expect("write dep-info");

        let inputs = hash_inputs(
            &dep,
            &dir.path().join("fallback.rs"),
            dir.path(),
            &HashCache::default(),
        );

        let key = dir
            .path()
            .join("src/main.rs")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            inputs.get(&key),
            Some(&hash_path(&src).expect("hash")),
            "inputs: {inputs:?}"
        );
        assert!(!inputs.contains_key("src/main.rs"));
    }

    #[test]
    fn stamps_follow_file_changes() {
        let dir = tempdir().expect("temp dir");
        let src = dir.path().join("main.rs");
        fs::write(&src, "fn main() {}").expect("write src");

        let stamp = super::FileStamp::of(&src).expect("stamp");
        assert!(stamp.matches(&src));

        fs::write(&src, "fn main() { work(); }").expect("modify src");
        assert!(
            !stamp.matches(&src),
            "a rewritten file is not the same input"
        );
        assert!(!stamp.matches(&dir.path().join("absent.rs")));
    }

    #[test]
    fn detects_fresh_and_stale_units() {
        let dir = tempdir().expect("temp dir");
        let src = dir.path().join("main.rs");
        let artifact = dir.path().join("app.exe");
        let fp_path = dir.path().join("fp.json");

        fs::write(&src, "fn main() {}").expect("write src");
        fs::write(&artifact, "binary").expect("write artifact");

        let inputs: BTreeMap<String, String> = [(
            src.to_string_lossy().into_owned(),
            hash_path(&src).expect("hash"),
        )]
        .into();
        let fp = UnitFingerprint {
            config_hash: "cfg1".to_owned(),
            input_stamps: super::input_stamps(&inputs),
            inputs,
            artifacts: vec![artifact.to_string_lossy().into_owned()],
            script_output: None,
            watched_env: BTreeMap::default(),
            watched_paths: BTreeMap::default(),
        };

        save_fingerprint(&fp_path, &fp).expect("save");
        let loaded = load_fingerprint(&fp_path).expect("load");
        assert!(is_fresh(
            &loaded,
            "cfg1",
            dir.path(),
            &HashCache::default(),
            &ArtifactIndex::default(),
            &BTreeMap::new()
        ));
        assert!(!is_fresh(
            &loaded,
            "cfg2",
            dir.path(),
            &HashCache::default(),
            &ArtifactIndex::default(),
            &BTreeMap::new()
        ));

        fs::write(&src, "fn main() { println!(\"hi\"); }").expect("modify src");
        assert!(!is_fresh(
            &loaded,
            "cfg1",
            dir.path(),
            &HashCache::default(),
            &ArtifactIndex::default(),
            &BTreeMap::new()
        ));
    }

    #[test]
    fn recognizes_immutable_fetch_trees() {
        let sum = "b".repeat(64);
        let reg = std::path::PathBuf::from(format!("/home/.openbuild/src/{sum}/src/lib.rs"));
        assert_eq!(
            fetch_root_identity(&reg).as_deref(),
            Some(format!("registry:{sum}").as_str())
        );
        let git = std::path::PathBuf::from(format!(
            "/home/.openbuild/git/checkouts/{sum}/crates/plainui/src/lib.rs"
        ));
        assert_eq!(
            fetch_root_identity(&git).as_deref(),
            Some(format!("git:{sum}").as_str())
        );
        let workspace = dir_workspace_path();
        assert_eq!(fetch_root_identity(&workspace), None);
    }

    fn dir_workspace_path() -> std::path::PathBuf {
        std::path::PathBuf::from("/home/projects/demo/crates/app/src/main.rs")
    }

    #[test]
    fn artifact_index_resolves_existing_and_missing_files() {
        let dir = tempdir().expect("temp dir");
        let existing = dir.path().join("libdemo.rlib");
        fs::write(&existing, "bin").expect("write");
        let missing = dir.path().join("gone.rlib");
        let index = ArtifactIndex::default();
        assert!(index.exists(&existing));
        assert!(index.exists(&existing));
        assert!(!index.exists(&missing));
        // A file created after the first lookup in a later dir is still found.
        fs::write(&missing, "bin").expect("write");
        let index = ArtifactIndex::default();
        assert!(index.exists(&existing));
        assert!(index.exists(&missing));
    }

    #[test]
    fn recognizes_content_addressed_pool_directories() {
        let sum = "a".repeat(64);
        assert_eq!(
            pool_checksum_for_root(std::path::Path::new(&format!("/home/src/{sum}"))),
            Some(sum)
        );
        assert_eq!(
            pool_checksum_for_root(std::path::Path::new("/home/src/not-a-hash")),
            None
        );
    }

    #[test]
    fn checks_inputs_confined_to_allowed_roots() {
        let root = std::path::Path::new("pool/abc");
        let out = std::path::Path::new("target/debug/build/demo/out");
        let confined = BTreeMap::from([("pool/abc/src/lib.rs".to_owned(), "h".to_owned())]);
        let generated = BTreeMap::from([(
            "target/debug/build/demo/out/private.rs".to_owned(),
            "h".to_owned(),
        )]);
        let escaped = BTreeMap::from([("elsewhere/passwd".to_owned(), "h".to_owned())]);

        assert!(inputs_confined_to_root(&confined, &[root]));
        assert!(inputs_confined_to_root(&generated, &[root, out]));
        assert!(!inputs_confined_to_root(&escaped, &[root, out]));
        assert!(!inputs_confined_to_root(&BTreeMap::new(), &[root]));
    }

    #[test]
    fn disk_backed_hash_cache_reuses_unchanged_files() {
        let dir = tempdir().expect("temp dir");
        let src = dir.path().join("main.rs");
        let cache_path = dir.path().join("hash-cache.json");
        fs::write(&src, "fn main() {}").expect("write src");

        let first = {
            let cache = HashCache::with_disk(&cache_path);
            let hash = cache.hash_path(&src).expect("hash");
            cache.save();
            hash
        };

        // A fresh process reloads the persisted stamp and skips re-reading.
        let second = {
            let cache = HashCache::with_disk(&cache_path);
            let hash = cache.hash_path(&src).expect("hash");
            cache.save();
            hash
        };
        assert_eq!(first, second);

        fs::write(&src, "fn main() { work(); }").expect("modify src");
        let third = {
            let cache = HashCache::with_disk(&cache_path);
            let hash = cache.hash_path(&src).expect("hash");
            cache.save();
            hash
        };
        assert_ne!(first, third);
        assert_eq!(third, hash_path(&src).expect("fresh hash"));
    }

    #[test]
    fn source_list_store_tracks_tree_changes() {
        use super::SourceListStore;

        let dir = tempdir().expect("temp dir");
        let root = dir.path().join("pkg");
        fs::create_dir_all(root.join("src")).expect("src dir");
        fs::write(root.join("src/lib.rs"), "one").expect("write lib");
        let list_path = dir.path().join("source-lists.json");
        let cache = HashCache::default();

        let first = {
            let mut store = SourceListStore::with_disk(&list_path);
            let hash = store.source_hash(&root, &cache).expect("hash");
            store.save();
            hash
        };
        // Unchanged tree: identical identity from the persisted listing.
        let second = {
            let store = SourceListStore::with_disk(&list_path);
            let mut store = store;
            store.source_hash(&root, &cache).expect("hash again")
        };
        assert_eq!(first, second);

        // Content change is picked up.
        fs::write(root.join("src/lib.rs"), "two").expect("modify lib");
        let third = {
            let mut store = SourceListStore::with_disk(&list_path);
            let hash = store.source_hash(&root, &cache).expect("hash changed");
            store.save();
            hash
        };
        assert_ne!(first, third);

        // Added file (parent dir stamp changes) rebuilds the listing.
        fs::write(root.join("src/extra.rs"), "new").expect("write extra");
        let fourth = {
            let mut store = SourceListStore::with_disk(&list_path);
            store.source_hash(&root, &cache).expect("hash added")
        };
        assert_ne!(third, fourth);
    }

    #[test]
    fn fingerprint_store_round_trips_and_migrates_legacy_files() {
        let dir = tempdir().expect("temp dir");
        let path = dir.path().join("demo-abc.json");
        let fp = UnitFingerprint {
            config_hash: "cfg".to_owned(),
            inputs: BTreeMap::from([("a.rs".to_owned(), "hash".to_owned())]),
            input_stamps: BTreeMap::default(),
            artifacts: vec!["demo.rlib".to_owned()],
            script_output: None,
            watched_env: BTreeMap::default(),
            watched_paths: BTreeMap::default(),
        };

        // A legacy per-unit file is adopted into the index and removed on flush.
        save_fingerprint(&path, &fp).expect("legacy save");
        let store = FingerprintStore::new(dir.path());
        assert_eq!(store.get(&path), Some(fp.clone()));
        store.flush();
        assert!(dir.path().join(FINGERPRINT_INDEX_NAME).is_file());
        assert!(!path.exists(), "legacy file removed after migration");

        // A fresh store reads the index without the legacy file.
        let reopened = FingerprintStore::new(dir.path());
        assert_eq!(reopened.get(&path), Some(fp.clone()));
        assert!(reopened.get(&dir.path().join("missing.json")).is_none());

        // New fingerprints are persisted and stale ones pruned.
        let other = dir.path().join("other-def.json");
        reopened.insert(&other, fp.clone());
        reopened.retain(&BTreeSet::from(["other-def.json".to_owned()]));
        reopened.flush();
        let final_store = FingerprintStore::new(dir.path());
        assert!(final_store.get(&path).is_none());
        assert_eq!(final_store.get(&other), Some(fp));
    }
}
