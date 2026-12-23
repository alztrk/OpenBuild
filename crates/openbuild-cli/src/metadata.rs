//! The `metadata` subcommand.

use std::path::PathBuf;

use openbuild_engine::Session;
use openbuild_ide::metadata;

use crate::build;

/// Usage text of the `metadata` subcommand.
pub const USAGE: &str = "\
Usage: openbuild metadata [OPTIONS]

Options:
  --manifest-path <PATH>  Path to a manifest or a directory (default: .)
  --target <TRIPLE>       Target triple
  --format-version <N>    Metadata format version (only 1)
  --no-deps               Only include workspace members
  -h, --help              Print this help";

/// Options accepted by `openbuild metadata`.
#[derive(Debug, Clone)]
struct MetadataOptions {
    manifest_path: PathBuf,
    target: Option<String>,
    no_deps: bool,
    format_version: u64,
}

impl Default for MetadataOptions {
    fn default() -> Self {
        Self {
            manifest_path: PathBuf::from("."),
            target: None,
            no_deps: false,
            format_version: metadata::FORMAT_VERSION,
        }
    }
}

/// Runs the `metadata` subcommand.
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let options = parse_args(args)?;
    if options.format_version != metadata::FORMAT_VERSION {
        return Err(format!(
            "unsupported metadata format version `{}` (supported: {})",
            options.format_version,
            metadata::FORMAT_VERSION
        ));
    }

    let (workspace, resolution, toolchain, platform) =
        build::load_session(&options.manifest_path, options.target.as_deref())?;
    let session = Session::new(&workspace, &resolution, &toolchain, &platform);
    let value = metadata::render(&session, !options.no_deps).map_err(|error| error.to_string())?;
    let rendered = serde_json::to_string(&value).map_err(|error| error.to_string())?;

    println!("{rendered}");

    Ok(())
}

fn parse_args(args: &[String]) -> Result<MetadataOptions, String> {
    let mut options = MetadataOptions::default();
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--manifest-path" => {
                options.manifest_path = PathBuf::from(next_value(&mut iter, arg)?);
            }
            "--target" => options.target = Some(next_value(&mut iter, arg)?.to_owned()),
            "--no-deps" => options.no_deps = true,
            "--format-version" => {
                options.format_version = next_value(&mut iter, arg)?
                    .parse()
                    .map_err(|_| "`--format-version` expects a number".to_owned())?;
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
        let options = parse_args(&args(&[
            "--manifest-path",
            "demo",
            "--no-deps",
            "--format-version",
            "1",
        ]))
        .expect("valid args");

        assert_eq!(options.manifest_path, std::path::Path::new("demo"));
        assert!(options.no_deps);
        assert_eq!(options.format_version, 1);
    }

    #[test]
    fn rejects_unknown_arguments() {
        assert!(parse_args(&args(&["--nope"])).is_err());
        assert!(parse_args(&args(&["--format-version", "x"])).is_err());
    }
}
