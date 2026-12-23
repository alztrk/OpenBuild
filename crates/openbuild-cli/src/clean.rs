//! The `clean` subcommand.

use std::path::PathBuf;

use openbuild_manifest::Workspace;

/// Usage text of the `clean` subcommand.
pub const USAGE: &str = "\
Usage: openbuild clean [OPTIONS]

Options:
  --manifest-path <PATH>  Path to a manifest or a directory (default: .)
  --release               Remove only the release profile
  -h, --help              Print this help";

/// Options accepted by `openbuild clean`.
#[derive(Debug, Clone)]
pub struct CleanOptions {
    /// Manifest or directory to load.
    pub manifest_path: PathBuf,
    /// Remove only `target/release`.
    pub release: bool,
}

impl Default for CleanOptions {
    fn default() -> Self {
        Self {
            manifest_path: PathBuf::from("."),
            release: false,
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
    let directory = if options.release {
        workspace.root.join("target").join("release")
    } else {
        workspace.root.join("target")
    };

    if !directory.exists() {
        println!("clean: nothing to remove");
        return Ok(());
    }

    std::fs::remove_dir_all(&directory)
        .map_err(|error| format!("failed to remove `{}`: {error}", directory.display()))?;
    println!("clean: removed {}", directory.display());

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
