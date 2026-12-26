//! Toolchain, SDK and linker discovery for OpenBuild.
//!
//! Locates `rustc` through `RUSTC` or `PATH` and queries its version, host
//! triple and sysroot. SDK and linker discovery build on this metadata in a
//! later phase. Independent of other `openbuild-*` crates.

use std::collections::BTreeMap;
use std::env;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors produced while discovering or querying a toolchain.
#[derive(Debug, Error)]
pub enum ToolchainError {
    /// No `rustc` executable was found.
    #[error("no `rustc` was found; set RUSTC or add it to PATH")]
    RustcNotFound,
    /// A `rustc` invocation could not be started.
    #[error("failed to run `{command}`: {source}")]
    Spawn {
        /// Command that was attempted.
        command: String,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// A `rustc` invocation exited unsuccessfully.
    #[error("`{command}` failed: {stderr}")]
    Failed {
        /// Command that was attempted.
        command: String,
        /// Captured standard error.
        stderr: String,
    },
    /// `rustc` output could not be understood.
    #[error("could not parse `rustc` output: {output}")]
    InvalidOutput {
        /// Offending output.
        output: String,
    },
}

/// A discovered Rust toolchain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toolchain {
    rustc: PathBuf,
    version: String,
    host: String,
    sysroot: PathBuf,
    cfg: BTreeMap<String, Vec<String>>,
    linker_args: Vec<String>,
    workspace_wrapper: Option<PathBuf>,
}

impl Toolchain {
    /// Finds `rustc` through `RUSTC` or `PATH` and queries its metadata.
    pub fn discover() -> Result<Self, ToolchainError> {
        let explicit_rustc = env::var_os("RUSTC")
            .map(PathBuf::from)
            .filter(|path| path.is_file());
        let initial_rustc = match &explicit_rustc {
            Some(path) => path.clone(),
            None => find_rustc_in_path()?,
        };

        // A cold toolchain query costs two `rustc` spawns. Cache the result on
        // disk keyed by everything that selects the toolchain: the rustc binary
        // and its stamps, `RUSTUP_TOOLCHAIN`, the rustup default-toolchain
        // setting and any `rust-toolchain.toml` up the directory tree. A cached
        // entry is only trusted when the resolved `rustc` still matches the
        // modification time and size recorded with it, so an in-place toolchain
        // update invalidates it.
        let cache_key = toolchain_cache_key(&initial_rustc);
        if let Some(key) = &cache_key
            && let Some(cached) = load_cached_toolchain(key)
        {
            return Ok(cached);
        }

        // `rustc -vV` (version/host) and `rustc --print sysroot --print cfg`
        // (sysroot/cfg) are independent queries. Running them concurrently
        // halves discovery's wall time, which otherwise dominates the prepare
        // phase of warm builds.
        let (verbose, combined) = std::thread::scope(|scope| {
            let version_handle = scope.spawn(|| run_rustc(&initial_rustc, &["-vV"]));
            let sysroot_handle = scope
                .spawn(|| run_rustc(&initial_rustc, &["--print", "sysroot", "--print", "cfg"]));
            (version_handle.join(), sysroot_handle.join())
        });
        let verbose = verbose.unwrap_or_else(|_| {
            Err(ToolchainError::InvalidOutput {
                output: "toolchain version query panicked".to_owned(),
            })
        })?;
        let combined = combined.unwrap_or_else(|_| {
            Err(ToolchainError::InvalidOutput {
                output: "toolchain sysroot query panicked".to_owned(),
            })
        })?;

        let field = |name: &str| {
            verbose
                .lines()
                .find_map(|line| line.strip_prefix(name))
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned)
                .ok_or_else(|| ToolchainError::InvalidOutput {
                    output: verbose.clone(),
                })
        };

        let version = field("release: ")?;
        let host = field("host: ")?;
        let mut lines = combined.lines();
        let sysroot_line = lines
            .next()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .ok_or_else(|| ToolchainError::InvalidOutput {
                output: combined.clone(),
            })?;
        let sysroot = PathBuf::from(sysroot_line);
        let cfg = parse_cfg(lines);

        // Bypass the rustup proxy shim when `RUSTC` was not pinned explicitly.
        // Inside one invocation the sysroot already matches the active toolchain,
        // so calling the real binary avoids per-unit shim overhead.
        let rustc = if explicit_rustc.is_some() {
            initial_rustc
        } else {
            direct_rustc(&sysroot).unwrap_or(initial_rustc)
        };
        let linker_args = discover_fast_linker(&host, &sysroot);

        let toolchain = Self {
            rustc,
            version,
            host,
            sysroot,
            cfg,
            linker_args,
            workspace_wrapper: None,
        };
        if let Some(key) = &cache_key {
            store_cached_toolchain(key, &toolchain);
        }
        Ok(toolchain)
    }

    /// Path of the `rustc` executable.
    #[must_use]
    pub fn rustc(&self) -> &Path {
        &self.rustc
    }

    /// Path of the `rustdoc` executable, resolved next to `rustc`.
    #[must_use]
    pub fn rustdoc(&self) -> PathBuf {
        self.rustc
            .with_file_name(format!("rustdoc{}", env::consts::EXE_SUFFIX))
    }

    /// Workspace-only compiler wrapper configured for this toolchain, if any.
    #[must_use]
    pub fn workspace_wrapper(&self) -> Option<&Path> {
        self.workspace_wrapper.as_deref()
    }

    /// Returns this toolchain with workspace members compiled through
    /// `wrapper` (like `RUSTC_WORKSPACE_WRAPPER`, used by `openbuild clippy`).
    #[must_use]
    pub fn with_workspace_wrapper(mut self, wrapper: impl Into<PathBuf>) -> Self {
        self.workspace_wrapper = Some(wrapper.into());
        self
    }

    /// Path of the `clippy-driver` executable, resolved next to `rustc`.
    #[must_use]
    pub fn clippy_driver(&self) -> PathBuf {
        self.rustc
            .with_file_name(format!("clippy-driver{}", env::consts::EXE_SUFFIX))
    }

    /// Path of the `rustfmt` executable, resolved next to `rustc`.
    #[must_use]
    pub fn rustfmt(&self) -> PathBuf {
        self.rustc
            .with_file_name(format!("rustfmt{}", env::consts::EXE_SUFFIX))
    }

    /// Compiler version, such as `1.100.1`.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Host triple the compiler runs on.
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Compiler sysroot.
    #[must_use]
    pub fn sysroot(&self) -> &Path {
        &self.sysroot
    }

    /// Parsed `rustc --print cfg` key/value entries for the host target.
    ///
    /// Flag-style entries without `="..."` are stored with an empty value list.
    #[must_use]
    pub fn cfg(&self) -> &BTreeMap<String, Vec<String>> {
        &self.cfg
    }

    /// `CARGO_CFG_*` environment variables derived from `rustc --print cfg`.
    #[must_use]
    pub fn cargo_cfg_env(&self) -> Vec<(String, String)> {
        self.cfg
            .iter()
            .map(|(key, values)| {
                let env_name = format!("CARGO_CFG_{}", key.to_ascii_uppercase());
                (env_name, values.join(","))
            })
            .collect()
    }

    /// Recommended `rustc` flags selecting the fastest discovered linker
    /// (`lld-link` / `rust-lld` on Windows MSVC, `mold` / `ld.lld` on Linux).
    #[must_use]
    pub fn linker_args(&self) -> &[String] {
        &self.linker_args
    }

    /// Stable fingerprint of the toolchain for cache keys.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        format!(
            "{}|{}|{}|{}",
            self.version,
            self.host,
            self.sysroot.display(),
            self.linker_args.join(" ")
        )
    }

    /// Parses the toolchain's MSRV-style version as `(major, minor, patch)`.
    #[must_use]
    pub fn version_parts(&self) -> Option<(u64, u64, u64)> {
        let mut parts = self.version.split('.').map(str::parse::<u64>);
        let major = parts.next()?.ok()?;
        let minor = parts.next()?.ok()?;
        let patch = parts.next().and_then(Result::ok).unwrap_or(0);

        Some((major, minor, patch))
    }

    /// Whether this is a nightly (or dev) compiler, the only channel that
    /// accepts `-Z` flags without opting in through `RUSTC_BOOTSTRAP`.
    #[must_use]
    pub fn is_nightly(&self) -> bool {
        self.version.contains("nightly") || self.version.contains("dev")
    }

    /// Whether an alternate codegen backend (`cranelift`) can be used with
    /// this toolchain.
    ///
    /// The backend must be installed as a rustc component (a shared library
    /// named `rustc_codegen_<name>*` in the sysroot's `codegen-backends`
    /// directory) and selected through the unstable `-Z codegen-backend`
    /// flag, so only nightly toolchains qualify.
    #[must_use]
    pub fn supports_codegen_backend(&self, name: &str) -> bool {
        if name == "llvm" {
            return true;
        }
        if !self.is_nightly() {
            return false;
        }
        let dir = self
            .sysroot
            .join("lib")
            .join("rustlib")
            .join(&self.host)
            .join("codegen-backends");
        let prefix = format!("rustc_codegen_{name}");
        std::fs::read_dir(dir).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(prefix.as_str())
            })
        })
    }
}

/// On-disk cache of a [`Toolchain::discover`] result.
///
/// Stores the parsed toolchain plus the modification time and size of the
/// resolved `rustc`, so a cached entry can be validated against the binary it
/// points at before being trusted.
#[derive(Serialize, Deserialize)]
struct CachedToolchain {
    rustc: PathBuf,
    version: String,
    host: String,
    sysroot: PathBuf,
    cfg: BTreeMap<String, Vec<String>>,
    linker_args: Vec<String>,
    rustc_mtime_nanos: u64,
    rustc_size: u64,
}

/// Root of the toolchain discovery cache: `$OPENBUILD_HOME/toolchain`, else
/// `~/.openbuild/toolchain`. Returns `None` when no home can be determined, in
/// which case discovery simply runs uncached rather than polluting the
/// current directory.
fn toolchain_cache_dir() -> Option<PathBuf> {
    let home = env::var_os("OPENBUILD_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("USERPROFILE")
                .or_else(|| env::var_os("HOME"))
                .map(|home| PathBuf::from(home).join(".openbuild"))
        })?;
    Some(home.join("toolchain"))
}

/// `(mtime nanos, size)` of `path`, or `None` when it cannot be stat'ed.
fn file_stamps(path: &Path) -> Option<(u64, u64)> {
    let metadata = std::fs::metadata(path).ok()?;
    let nanos = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((u64::try_from(nanos).ok()?, metadata.len()))
}

/// The rustup `settings.toml` that records the default toolchain, if any.
fn rustup_settings_toml() -> Option<PathBuf> {
    let rustup_home = env::var_os("RUSTUP_HOME").map(PathBuf::from).or_else(|| {
        env::var_os("USERPROFILE")
            .or_else(|| env::var_os("HOME"))
            .map(|home| PathBuf::from(home).join(".rustup"))
    })?;
    Some(rustup_home.join("settings.toml"))
}

/// The nearest `rust-toolchain.toml` (or legacy `rust-toolchain`) at or above
/// the current directory, mirroring how the rustup proxy selects a toolchain.
fn rust_toolchain_file() -> Option<PathBuf> {
    let mut dir = env::current_dir().ok()?;
    loop {
        for name in ["rust-toolchain.toml", "rust-toolchain"] {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        if !dir.pop() {
            return None;
        }
    }
}

/// Stable cache key for the toolchain selected by `initial_rustc`.
///
/// Folds in everything that can change the resolved toolchain: the rustc
/// binary's path and stamps, `RUSTUP_TOOLCHAIN`, the rustup default-toolchain
/// setting and any `rust-toolchain.toml` up the tree. Returns `None` when the
/// rustc binary cannot be stat'ed, disabling the cache for this discovery.
fn toolchain_cache_key(initial_rustc: &Path) -> Option<String> {
    let (rustc_nanos, rustc_size) = file_stamps(initial_rustc)?;

    let mut key = String::new();
    key.push_str(&initial_rustc.display().to_string());
    key.push('\0');
    key.push_str(&rustc_nanos.to_string());
    key.push('\0');
    key.push_str(&rustc_size.to_string());
    key.push('\0');
    key.push_str(env::var("RUSTUP_TOOLCHAIN").unwrap_or_default().as_str());
    key.push('\0');

    match rustup_settings_toml().and_then(|path| file_stamps(&path)) {
        Some((nanos, size)) => {
            key.push_str(&nanos.to_string());
            key.push('\0');
            key.push_str(&size.to_string());
        }
        None => key.push_str("no-settings"),
    }
    key.push('\0');

    match rust_toolchain_file().and_then(|path| file_stamps(&path)) {
        Some((nanos, size)) => {
            key.push_str(&nanos.to_string());
            key.push('\0');
            key.push_str(&size.to_string());
        }
        None => key.push_str("no-toolchain-file"),
    }

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    Some(format!("{:016x}", hasher.finish()))
}

/// Loads and validates a cached toolchain, or `None` when absent or stale.
fn load_cached_toolchain(key: &str) -> Option<Toolchain> {
    let path = toolchain_cache_dir()?.join(format!("{key}.json"));
    let cached: CachedToolchain = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
    let (nanos, size) = file_stamps(&cached.rustc)?;
    if nanos != cached.rustc_mtime_nanos || size != cached.rustc_size {
        return None;
    }
    Some(Toolchain {
        rustc: cached.rustc,
        version: cached.version,
        host: cached.host,
        sysroot: cached.sysroot,
        cfg: cached.cfg,
        linker_args: cached.linker_args,
        workspace_wrapper: None,
    })
}

/// Best-effort write of a discovered toolchain to the cache. Failures are
/// ignored: the cache is a pure optimization and never affects correctness.
fn store_cached_toolchain(key: &str, toolchain: &Toolchain) {
    let Some(dir) = toolchain_cache_dir() else {
        return;
    };
    let Some((nanos, size)) = file_stamps(&toolchain.rustc) else {
        return;
    };
    let cached = CachedToolchain {
        rustc: toolchain.rustc.clone(),
        version: toolchain.version.clone(),
        host: toolchain.host.clone(),
        sysroot: toolchain.sysroot.clone(),
        cfg: toolchain.cfg.clone(),
        linker_args: toolchain.linker_args.clone(),
        rustc_mtime_nanos: nanos,
        rustc_size: size,
    };
    let Ok(bytes) = serde_json::to_vec(&cached) else {
        return;
    };
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let tmp = dir.join(format!("{key}.tmp"));
    if std::fs::write(&tmp, &bytes).is_ok() {
        let _ = std::fs::rename(&tmp, dir.join(format!("{key}.json")));
    }
}

fn direct_rustc(sysroot: &Path) -> Option<PathBuf> {
    let exe = if cfg!(windows) { "rustc.exe" } else { "rustc" };
    let candidate = sysroot.join("bin").join(exe);
    candidate.is_file().then_some(candidate)
}

#[cfg_attr(windows, allow(dead_code))]
fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    for directory in env::split_paths(&path) {
        let candidate = directory.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn discover_fast_linker(host: &str, sysroot: &Path) -> Vec<String> {
    let rustlib_bin = sysroot.join("lib").join("rustlib").join(host).join("bin");

    if host.ends_with("-windows-msvc") {
        // Prefer Rust's bundled `rust-lld.exe` (version-matched with `rustc`'s
        // LLVM and invoked cleanly with `-flavor link`). Do not pick
        // `gcc-ld\lld-link.exe`, which injects the flavor internally and fails
        // when `rustc` passes `-flavor link`.
        let bundled = rustlib_bin.join("rust-lld.exe");
        if bundled.is_file() {
            return vec!["-C".to_owned(), format!("linker={}", bundled.display())];
        }
    } else if host.contains("linux") {
        if find_in_path("mold").is_some() {
            return vec!["-C".to_owned(), "link-arg=-fuse-ld=mold".to_owned()];
        }
        if find_in_path("ld.lld").is_some() {
            return vec!["-C".to_owned(), "link-arg=-fuse-ld=lld".to_owned()];
        }
    }

    Vec::new()
}

fn parse_cfg<'a>(lines: impl Iterator<Item = &'a str>) -> BTreeMap<String, Vec<String>> {
    let mut cfg: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for line in lines {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        if let Some((key, raw_value)) = line.split_once('=') {
            let value = raw_value
                .strip_prefix('"')
                .and_then(|rest| rest.strip_suffix('"'))
                .unwrap_or(raw_value);
            cfg.entry(key.to_owned())
                .or_default()
                .push(value.to_owned());
        } else {
            cfg.entry(line.to_owned()).or_default();
        }
    }

    cfg
}

fn find_rustc_in_path() -> Result<PathBuf, ToolchainError> {
    let names: &[&str] = if cfg!(windows) {
        &["rustc.exe", "rustc"]
    } else {
        &["rustc"]
    };

    if let Some(path) = env::var_os("PATH") {
        for directory in env::split_paths(&path) {
            for name in names {
                let candidate = directory.join(name);
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
    }

    Err(ToolchainError::RustcNotFound)
}

fn run_rustc(rustc: &Path, args: &[&str]) -> Result<String, ToolchainError> {
    let command = format!("{} {}", rustc.display(), args.join(" "));
    let output =
        Command::new(rustc)
            .args(args)
            .output()
            .map_err(|source| ToolchainError::Spawn {
                command: command.clone(),
                source,
            })?;

    if !output.status.success() {
        return Err(ToolchainError::Failed {
            command,
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }

    String::from_utf8(output.stdout).map_err(|error| ToolchainError::InvalidOutput {
        output: error.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::Toolchain;

    #[test]
    fn discovers_the_rust_toolchain() {
        let toolchain = Toolchain::discover().expect("rustc is installed");

        assert!(toolchain.rustc().is_file());
        assert!(
            toolchain.version().starts_with('1'),
            "{}",
            toolchain.version()
        );
        assert!(toolchain.host().contains('-'));
        assert!(toolchain.sysroot().is_absolute());
    }

    #[test]
    fn fingerprints_are_stable() {
        let toolchain = Toolchain::discover().expect("rustc is installed");

        assert_eq!(toolchain.fingerprint(), toolchain.fingerprint());
        assert!(toolchain.fingerprint().contains(toolchain.host()));
        assert!(toolchain.version_parts().is_some());
    }

    #[test]
    fn collects_real_cfg_entries() {
        let toolchain = Toolchain::discover().expect("rustc is installed");
        let cfg_env = toolchain.cargo_cfg_env();

        assert!(
            cfg_env
                .iter()
                .any(|(name, value)| name == "CARGO_CFG_TARGET_ARCH" && !value.is_empty()),
            "missing CARGO_CFG_TARGET_ARCH"
        );
        assert!(
            cfg_env
                .iter()
                .any(|(name, value)| name == "CARGO_CFG_TARGET_OS" && !value.is_empty()),
            "missing CARGO_CFG_TARGET_OS"
        );
        assert!(
            toolchain.cfg().contains_key("target_endian"),
            "missing target_endian"
        );
    }

    #[test]
    fn parses_cfg_flags_and_multivalues() {
        let parsed = super::parse_cfg(
            [
                "unix",
                "target_feature=\"sse\"",
                "target_feature=\"sse2\"",
                "target_endian=\"little\"",
            ]
            .into_iter(),
        );

        assert_eq!(parsed.get("unix").map(Vec::as_slice), Some(&[][..]));
        assert_eq!(
            parsed.get("target_feature").map(Vec::as_slice),
            Some(&["sse".to_owned(), "sse2".to_owned()][..])
        );
        assert_eq!(
            parsed.get("target_endian").map(Vec::as_slice),
            Some(&["little".to_owned()][..])
        );
    }

    #[test]
    fn discovers_fast_linker_when_available() {
        let toolchain = Toolchain::discover().expect("rustc is installed");
        if toolchain.host().ends_with("-windows-msvc") {
            assert!(
                !toolchain.linker_args().is_empty(),
                "expected bundled lld-link / rust-lld on Windows MSVC"
            );
        }
    }

    #[test]
    fn cached_toolchain_serde_roundtrip() {
        let cached = super::CachedToolchain {
            rustc: std::path::PathBuf::from("/usr/bin/rustc"),
            version: "1.80.0".to_owned(),
            host: "x86_64-unknown-linux-gnu".to_owned(),
            sysroot: std::path::PathBuf::from("/usr"),
            cfg: [("target_endian".to_owned(), vec!["little".to_owned()])]
                .into_iter()
                .collect(),
            linker_args: vec!["-C".to_owned(), "linker=rust-lld".to_owned()],
            rustc_mtime_nanos: 1_700_000_000_000_000_000,
            rustc_size: 12_345,
        };

        let bytes = serde_json::to_vec(&cached).expect("serialize");
        let decoded: super::CachedToolchain = serde_json::from_slice(&bytes).expect("deserialize");

        assert_eq!(cached.rustc, decoded.rustc);
        assert_eq!(cached.version, decoded.version);
        assert_eq!(cached.host, decoded.host);
        assert_eq!(cached.sysroot, decoded.sysroot);
        assert_eq!(cached.cfg, decoded.cfg);
        assert_eq!(cached.linker_args, decoded.linker_args);
        assert_eq!(cached.rustc_mtime_nanos, decoded.rustc_mtime_nanos);
        assert_eq!(cached.rustc_size, decoded.rustc_size);
    }

    #[test]
    fn discover_is_idempotent_across_cache() {
        // The first call populates the on-disk cache; the second must return
        // an identical toolchain. Whether the second call is served from the
        // cache or re-discovered, the results must agree, so this guards the
        // cached path against returning a stale or malformed toolchain.
        let first = Toolchain::discover().expect("rustc is installed");
        let second = Toolchain::discover().expect("rustc is installed");
        assert_eq!(first, second);
    }
}
