//! Toolchain, SDK and linker discovery for OpenBuild.
//!
//! Locates `rustc` through `RUSTC` or `PATH` and queries its version, host
//! triple and sysroot. SDK and linker discovery build on this metadata in a
//! later phase. Independent of other `openbuild-*` crates.

use std::collections::BTreeMap;
use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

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
        // `rustc -vV` (version/host) and `rustc --print sysroot --print cfg`
        // (sysroot/cfg) are independent queries. Running them concurrently
        // halves discovery's wall time, which otherwise dominates the prepare
        // phase of warm builds.
        let (verbose, combined) = std::thread::scope(|scope| {
            let version_handle = scope.spawn(|| run_rustc(&initial_rustc, &["-vV"]));
            let sysroot_handle = scope.spawn(|| {
                run_rustc(&initial_rustc, &["--print", "sysroot", "--print", "cfg"])
            });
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

        Ok(Self {
            rustc,
            version,
            host,
            sysroot,
            cfg,
            linker_args,
        })
    }

    /// Path of the `rustc` executable.
    #[must_use]
    pub fn rustc(&self) -> &Path {
        &self.rustc
    }

    /// Path of the `rustdoc` executable, resolved next to `rustc`.
    #[must_use]
    pub fn rustdoc(&self) -> PathBuf {
        self.rustc.with_file_name("rustdoc")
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
}
