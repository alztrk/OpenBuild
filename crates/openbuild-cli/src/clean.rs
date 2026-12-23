//! The `clean` subcommand.

use std::ffi::OsStr;
use std::path::PathBuf;

use openbuild_engine::{TARGET_LOCK_FILE, TargetLock};
use openbuild_manifest::Workspace;

use crate::build;

/// Usage text of the `clean` subcommand.
pub const USAGE: &str = "\
Usage: openbuild clean [OPTIONS]

Options:
  --manifest-path <PATH>  Path to a manifest or a directory (default: .)
  --release               Remove only the release profile
  --target-dir <PATH>     Artifact directory (default: $OPENBUILD_TARGET_DIR or <workspace>/target)
  -h, --help              Print this help";

/// Options accepted by `openbuild clean`.
#[derive(Debug, Clone)]
pub struct CleanOptions {
    /// Manifest or directory to load.
    pub manifest_path: PathBuf,
    /// Remove only `target/release`.
    pub release: bool,
    /// Artifact directory override.
    pub target_dir: Option<PathBuf>,
}

impl Default for CleanOptions {
    fn default() -> Self {
        Self {
            manifest_path: PathBuf::from("."),
            release: false,
            target_dir: None,
        }
    }
}

/// Runs the `clean` subcommand.
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let options = parse_args(args)?;
    let workspace = Workspace::load(&options.manifest_path).map_err(|error| error.to_string())?;
    let target = build::target_dir(&workspace, options.target_dir.as_deref());

    if !target.exists() {
        println!("clean: nothing to remove");
        return Ok(());
    }

    // Serializes with builds sharing this target directory.
    let _lock = TargetLock::acquire(&target).map_err(|error| error.to_string())?;

    if options.release {
        let directory = target.join("release");
        if !directory.exists() {
            println!("clean: nothing to remove");
            return Ok(());
        }
        std::fs::remove_dir_all(&directory)
            .map_err(|error| format!("failed to remove `{}`: {error}", directory.display()))?;
        println!("clean: removed {}", directory.display());
        return Ok(());
    }

    // The lock file stays: it is held open while everything else is removed.
    let mut removed = 0usize;
    let entries = std::fs::read_dir(&target)
        .map_err(|error| format!("failed to read `{}`: {error}", target.display()))?;
    for entry in entries {
        let path = entry
            .map_err(|error| format!("failed to read `{}`: {error}", target.display()))?
            .path();
        if path.file_name() == Some(OsStr::new(TARGET_LOCK_FILE)) {
            continue;
        }
        if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        }
        .map_err(|error| format!("failed to remove `{}`: {error}", path.display()))?;
        removed += 1;
    }

    if removed == 0 {
        println!("clean: nothing to remove");
    } else {
        println!("clean: removed {}", target.display());
    }

    Ok(())
}

fn parse_args(args: &[String]) -> Result<CleanOptions, String> {
    let mut options = CleanOptions::default();
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--manifest-path" => {
                options.manifest_path = PathBuf::from(next_value(&mut iter, arg)?);
            }
            "--release" => options.release = true,
            "--target-dir" => {
                options.target_dir = Some(PathBuf::from(next_value(&mut iter, arg)?));
            }
            other => return Err(format!("unrecognized argument `{other}`")),
        }
    }

    Ok(options)
}

fn next_value<'a>(
    iter: &mut impl Iterator<Item = &'a String>,
    flag: &str,
) -> Result<&'a str, String> {
    iter.next()
        .map(String::as_str)
        .ok_or_else(|| format!("missing value for `{flag}`"))
}

#[cfg(test)]
mod tests {
    use super::parse_args;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn parses_flags() {
        let options =
            parse_args(&args(&["--manifest-path", "demo", "--release"])).expect("valid args");

        assert_eq!(options.manifest_path, std::path::Path::new("demo"));
        assert!(options.release);
    }

    #[test]
    fn rejects_unknown_arguments() {
        assert!(parse_args(&args(&["--nope"])).is_err());
        assert!(parse_args(&args(&["--manifest-path"])).is_err());
    }
}
