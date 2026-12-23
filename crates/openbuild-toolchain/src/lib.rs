//! Toolchain, SDK and linker discovery for OpenBuild.
//!
//! Locates `rustc` through `RUSTC` or `PATH` and queries its version, host
//! triple and sysroot. SDK and linker discovery build on this metadata in a
//! later phase. Independent of other `openbuild-*` crates.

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
}

impl Toolchain {
    /// Finds `rustc` through `RUSTC` or `PATH` and queries its metadata.
    pub fn discover() -> Result<Self, ToolchainError> {
        let rustc = find_rustc()?;
        let verbose = run_rustc(&rustc, &["-vV"])?;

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
        let sysroot = PathBuf::from(run_rustc(&rustc, &["--print", "sysroot"])?.trim());

        Ok(Self {
            rustc,
            version,
            host,
            sysroot,
        })
    }

    /// Path of the `rustc` executable.
    #[must_use]
    pub fn rustc(&self) -> &Path {
        &self.rustc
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

    /// Stable fingerprint of the toolchain for cache keys.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        format!("{}|{}|{}", self.version, self.host, self.sysroot.display())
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

fn find_rustc() -> Result<PathBuf, ToolchainError> {
    if let Some(rustc) = env::var_os("RUSTC") {
        let path = PathBuf::from(rustc);
        if path.is_file() {
            return Ok(path);
        }
    }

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
}
