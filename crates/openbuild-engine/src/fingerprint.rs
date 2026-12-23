//! Deterministic unit hashing, `dep-info` parsing and freshness tracking.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use openbuild_buildscript::BuildScriptOutput;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::profile::ProfileSettings;
use crate::{CrateType, Unit};

/// Length (in hex chars) of the short unit hash passed to `-C metadata` and
/// `-C extra-filename`.
const SHORT_HASH_LEN: usize = 16;

/// Persisted freshness record for a compiled unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UnitFingerprint {
    /// Combined hash of flags, toolchain, features, dependencies and build
    /// script inputs.
    pub(crate) config_hash: String,
    /// SHA-256 of every source file reported by `rustc`'s `.d` dep-info file.
    pub(crate) inputs: BTreeMap<String, String>,
    /// Output artifacts that must still exist on disk.
    pub(crate) artifacts: Vec<String>,
    /// Captured `rustc` warnings replayed? No, warnings are emitted on compile;
    /// this stores the build script output when `unit` is a `BuildScript`.
    pub(crate) script_output: Option<SavedBuildScriptOutput>,
    /// Watched environment variables from `rerun-if-env-changed` (name -> value).
    pub(crate) watched_env: BTreeMap<String, Option<String>>,
    /// Watched paths from `rerun-if-changed` (path -> SHA-256 or directory marker).
    pub(crate) watched_paths: BTreeMap<String, String>,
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
        }
    }
}

/// Computes a stable short hex hash identifying a compilation unit.
///
/// The hash includes package identity, source, crate kind, edition, features,
/// profile settings, rustflags, toolchain fingerprint and dependency hashes so
/// two versions (or feature sets) of the same crate never collide in `deps/`.
pub(crate) fn compute_unit_hash(
    unit: &Unit,
    profile: &ProfileSettings,
    rustflags: &[String],
    toolchain_fingerprint: &str,
    dep_hashes: &[String],
    mode_tag: &str,
) -> String {
    let mut hasher = Sha256::new();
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
    update_str(&mut hasher, unit.edition.as_str());
    update_str(&mut hasher, &unit.src_path.to_string_lossy());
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
    for dep_hash in dep_hashes {
        update_str(&mut hasher, dep_hash);
    }

    hex_short(&hasher.finalize())
}

/// Computes the combined configuration hash used for up-to-date checks.
///
/// Unlike [`compute_unit_hash`], this also folds in the upstream build script
/// output and upstream dependency input hashes so any upstream change triggers
/// a rebuild.
pub(crate) fn compute_config_hash(
    unit_hash: &str,
    script: Option<&BuildScriptOutput>,
    dep_config_hashes: &[String],
) -> String {
    let mut hasher = Sha256::new();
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
    }
    for dep in dep_config_hashes {
        update_str(&mut hasher, "dep");
        update_str(&mut hasher, dep);
    }

    hex_full(&hasher.finalize())
}

/// Parses a `rustc` `.d` dep-info file and returns the unique input file paths.
pub(crate) fn parse_dep_info(contents: &str) -> Vec<PathBuf> {
    let mut paths: BTreeSet<PathBuf> = BTreeSet::new();

    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // Lines look like: `<target>: <dep1> <dep2> ...` or standalone deps
        // for `--emit=dep-info`.
        let Some((_target, rest)) = split_dep_line(trimmed) else {
            continue;
        };

        let mut current = String::new();
        let mut chars = rest.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                if let Some(&next) = chars.peek() {
                    if next == ' ' || next == '\\' || next == '#' || next == ':' {
                        current.push(chars.next().unwrap_or(ch));
                        continue;
                    }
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

/// Splits a makefile-style dependency line while ignoring Windows drive colons
/// like `C:\path`.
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

/// Hashes every input file referenced by `dep_info_path`.
///
/// Falls back to hashing `fallback_src` when the dep-info file is absent or
/// cannot be parsed.
pub(crate) fn hash_inputs(dep_info_path: &Path, fallback_src: &Path) -> BTreeMap<String, String> {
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
        if let Ok(hash) = hash_path(&path) {
            inputs.insert(path.to_string_lossy().into_owned(), hash);
        }
    }

    inputs
}

/// Hashes a file's contents, or records a missing/directory marker.
pub(crate) fn hash_path(path: &Path) -> io::Result<String> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok("missing".to_owned()),
        Err(error) => return Err(error),
    };

    if metadata.is_dir() {
        let mut hasher = Sha256::new();
        update_str(&mut hasher, "dir");
        let mut entries: Vec<_> = fs::read_dir(path)?.filter_map(Result::ok).collect();
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            update_str(&mut hasher, &entry.file_name().to_string_lossy());
            if let Ok(entry_meta) = entry.metadata() {
                update_str(&mut hasher, &entry_meta.len().to_string());
                if let Ok(modified) = entry_meta.modified() {
                    if let Ok(duration) = modified.duration_since(std::time::UNIX_EPOCH) {
                        update_str(&mut hasher, &duration.as_nanos().to_string());
                    }
                }
            }
        }
        return Ok(hex_full(&hasher.finalize()));
    }

    let bytes = fs::read(path)?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(hex_full(&hasher.finalize()))
}

/// Captures `rerun-if-changed` and `rerun-if-env-changed` state for a build script.
pub(crate) fn snapshot_build_script_watches(
    package_root: &Path,
    output: &BuildScriptOutput,
) -> (BTreeMap<String, String>, BTreeMap<String, Option<String>>) {
    let mut watched_paths = BTreeMap::new();
    for raw in &output.rerun_if_changed {
        let resolved = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            package_root.join(raw)
        };
        let hash = hash_path(&resolved).unwrap_or_else(|_| "error".to_owned());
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

/// Persists a fingerprint atomically to `path`.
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

/// Checks whether a cached unit fingerprint still matches the current workspace state.
///
/// Follows fail-open semantics: any missing file, mismatched hash or unreadable
/// input returns `false` so the unit is safely rebuilt.
pub(crate) fn is_fresh(
    saved: &UnitFingerprint,
    expected_config_hash: &str,
    package_root: &Path,
) -> bool {
    if saved.config_hash != expected_config_hash {
        return false;
    }

    if saved.artifacts.is_empty() || saved.inputs.is_empty() {
        return false;
    }

    for artifact in &saved.artifacts {
        if !Path::new(artifact).is_file() {
            return false;
        }
    }

    for (path, expected_hash) in &saved.inputs {
        let Ok(actual_hash) = hash_path(Path::new(path)) else {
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
        let Ok(actual_hash) = hash_path(&resolved) else {
            return false;
        };
        if &actual_hash != expected_hash {
            return false;
        }
    }

    true
}

/// Combines all input hashes of a unit into a single hash for downstream cache invalidation.
pub(crate) fn combined_fingerprint_hash(fingerprint: &UnitFingerprint) -> String {
    let mut hasher = Sha256::new();
    update_str(&mut hasher, &fingerprint.config_hash);
    for (path, hash) in &fingerprint.inputs {
        update_str(&mut hasher, path);
        update_str(&mut hasher, hash);
    }
    hex_full(&hasher.finalize())
}

fn crate_type_tag(crate_type: CrateType) -> &'static str {
    match crate_type {
        CrateType::Lib => "lib",
        CrateType::ProcMacro => "proc-macro",
        CrateType::Bin => "bin",
        CrateType::BuildScript => "build-script",
    }
}

fn update_str(hasher: &mut Sha256, value: &str) {
    let len = (value.len() as u64).to_le_bytes();
    hasher.update(len);
    hasher.update(value.as_bytes());
}

fn hex_full(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn hex_short(bytes: &[u8]) -> String {
    let full = hex_full(bytes);
    full[..SHORT_HASH_LEN].to_owned()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;

    use tempfile::tempdir;

    use super::{
        UnitFingerprint, hash_path, is_fresh, load_fingerprint, parse_dep_info, save_fingerprint,
    };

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
    fn detects_fresh_and_stale_units() {
        let dir = tempdir().expect("temp dir");
        let src = dir.path().join("main.rs");
        let artifact = dir.path().join("app.exe");
        let fp_path = dir.path().join("fp.json");

        fs::write(&src, "fn main() {}").expect("write src");
        fs::write(&artifact, "binary").expect("write artifact");

        let fp = UnitFingerprint {
            config_hash: "cfg1".to_owned(),
            inputs: [(
                src.to_string_lossy().into_owned(),
                hash_path(&src).expect("hash"),
            )]
            .into(),
            artifacts: vec![artifact.to_string_lossy().into_owned()],
            script_output: None,
            watched_env: BTreeMap::default(),
            watched_paths: BTreeMap::default(),
        };

        save_fingerprint(&fp_path, &fp).expect("save");
        let loaded = load_fingerprint(&fp_path).expect("load");
        assert!(is_fresh(&loaded, "cfg1", dir.path()));
        assert!(!is_fresh(&loaded, "cfg2", dir.path()));

        fs::write(&src, "fn main() { println!(\"hi\"); }").expect("modify src");
        assert!(!is_fresh(&loaded, "cfg1", dir.path()));
    }
}
