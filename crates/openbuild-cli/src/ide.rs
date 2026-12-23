//! The `ide` subcommand.

use std::path::PathBuf;

use openbuild_engine::Session;
use openbuild_ide::rust_project;

use crate::build;

/// Usage text of the `ide` subcommand.
pub const USAGE: &str = "\
Usage: openbuild ide <COMMAND> [OPTIONS]

Commands:
  rust-project  Generate rust-project.json for rust-analyzer

Options:
  --manifest-path <PATH>  Path to a manifest or a directory (default: .)
  --target <TRIPLE>       Target triple
  --target-dir <PATH>     Artifact directory (default: $OPENBUILD_TARGET_DIR or <workspace>/target)
  --output <PATH>         Where to write (default: <workspace>/rust-project.json)
  --stdout                Print the file instead of writing it
  -h, --help              Print this help";

/// Runs the `ide` subcommand.
pub fn run(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("rust-project") => rust_project_command(&args[1..]),
        Some("-h" | "--help") | None => {
            println!("{USAGE}");
            Ok(())
        }
        Some(other) => Err(format!("unrecognized ide command `{other}`")),
    }
}

#[derive(Debug, Clone)]
struct ProjectOptions {
    manifest_path: PathBuf,
    target: Option<String>,
    target_dir: Option<PathBuf>,
    output: Option<PathBuf>,
    stdout: bool,
}

impl Default for ProjectOptions {
    fn default() -> Self {
        Self {
            manifest_path: PathBuf::from("."),
            target: None,
            target_dir: None,
            output: None,
            stdout: false,
        }
    }
}

fn rust_project_command(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let options = parse_args(args)?;
    let (workspace, resolution, toolchain, platform) =
        build::load_session(&options.manifest_path, options.target.as_deref())?;
    let session = Session::new(&workspace, &resolution, &toolchain, &platform);
    let target_dir = build::target_dir(&workspace, options.target_dir.as_deref());
    let value = rust_project::render(&session, &target_dir).map_err(|error| error.to_string())?;
    let rendered = serde_json::to_string_pretty(&value).map_err(|error| error.to_string())?;

    if options.stdout {
        println!("{rendered}");
        return Ok(());
    }

    let path = options
        .output
        .unwrap_or_else(|| workspace.root.join("rust-project.json"));
    std::fs::write(&path, format!("{rendered}\n"))
        .map_err(|error| format!("failed to write `{}`: {error}", path.display()))?;
    println!("ide: wrote {}", path.display());

    Ok(())
}

fn parse_args(args: &[String]) -> Result<ProjectOptions, String> {
    let mut options = ProjectOptions::default();
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--manifest-path" => {
                options.manifest_path = PathBuf::from(next_value(&mut iter, arg)?);
            }
            "--target" => options.target = Some(next_value(&mut iter, arg)?.to_owned()),
            "--target-dir" => {
                options.target_dir = Some(PathBuf::from(next_value(&mut iter, arg)?));
            }
            "--output" => options.output = Some(PathBuf::from(next_value(&mut iter, arg)?)),
            "--stdout" => options.stdout = true,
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
            parse_args(&args(&["--manifest-path", "demo", "--stdout"])).expect("valid args");

        assert_eq!(options.manifest_path, std::path::Path::new("demo"));
        assert!(options.stdout);
        assert!(options.output.is_none());
    }

    #[test]
    fn rejects_unknown_arguments() {
        assert!(parse_args(&args(&["--nope"])).is_err());
        assert!(parse_args(&args(&["--output"])).is_err());
    }
}
