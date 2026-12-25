//! The `new` subcommand.

use std::path::PathBuf;

use crate::init::fs_name;
use crate::scaffold::{Scaffold, create_project};

/// Usage text of the `new` subcommand.
pub const USAGE: &str = "\
Usage: openbuild new <PATH> [OPTIONS]

Options:
  --name <NAME>            Package name (default: derived from the directory name)
  --version <VERSION>      Package version (default: 0.1.0)
  --edition <EDITION>      Rust edition (default: 2021)
  --license <LICENSE>      License expression (default: MIT OR Apache-2.0)
  --rust-version <VERSION> Rust toolchain version (default: 1.91)
  -h, --help               Print this help";

/// Options accepted by `openbuild new`.
#[derive(Debug, Clone)]
pub struct NewOptions {
    path: PathBuf,
    name: Option<String>,
    version: Option<String>,
    edition: Option<String>,
    license: Option<String>,
    rust_version: Option<String>,
}

impl NewOptions {
    /// Builds the scaffolding values, filling in defaults.
    fn scaffold(&self, name: String) -> Scaffold {
        Scaffold {
            name,
            version: self.version.clone().unwrap_or_else(|| "0.1.0".to_owned()),
            edition: self.edition.clone().unwrap_or_else(|| "2021".to_owned()),
            license: self
                .license
                .clone()
                .unwrap_or_else(|| "MIT OR Apache-2.0".to_owned()),
            rust_version: self
                .rust_version
                .clone()
                .unwrap_or_else(|| "1.91".to_owned()),
        }
    }
}

/// Runs the `new` subcommand.
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let options = parse_args(&mut args.iter())?;
    let path = &options.path;

    if path.join("Cargo.toml").is_file() {
        return Err(format!(
            "`{}` already contains a Cargo.toml",
            path.display()
        ));
    }

    let name = options
        .name
        .clone()
        .unwrap_or_else(|| fs_name(path).unwrap_or_else(|| "project".to_owned()));

    std::fs::create_dir_all(path)
        .map_err(|error| format!("failed to create directory `{}`: {error}", path.display()))?;
    let scaffold = options.scaffold(name.clone());

    println!("new: created OpenBuild project at {}", path.display());
    create_project(path, &scaffold)?;

    println!("  name: {name}");
    println!("  version: {}", scaffold.version);
    println!("  edition: {}", scaffold.edition);
    println!("  license: {}", scaffold.license);

    Ok(())
}

fn parse_args<'a>(args: &mut impl Iterator<Item = &'a String>) -> Result<NewOptions, String> {
    let mut options = NewOptions {
        path: PathBuf::new(),
        name: None,
        version: None,
        edition: None,
        license: None,
        rust_version: None,
    };

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--name" => options.name = Some(next_value(args, arg)?.to_owned()),
            "--version" => options.version = Some(next_value(args, arg)?.to_owned()),
            "--edition" => options.edition = Some(next_value(args, arg)?.to_owned()),
            "--license" => options.license = Some(next_value(args, arg)?.to_owned()),
            "--rust-version" => options.rust_version = Some(next_value(args, arg)?.to_owned()),
            _ if arg.starts_with('-') && arg.len() > 1 => {
                return Err(format!("unrecognized argument `{arg}`"));
            }
            _ => {
                if options.path.as_os_str().is_empty() {
                    options.path = PathBuf::from(arg);
                } else {
                    return Err(format!("unexpected argument `{arg}`"));
                }
            }
        }
    }

    if options.path.as_os_str().is_empty() {
        return Err("missing <PATH> argument".to_owned());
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
    use std::path::Path;

    use super::parse_args;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn parses_a_positional_path() {
        let options =
            parse_args(&mut args(&["demo", "--edition", "2024"]).iter()).expect("valid args");

        assert_eq!(options.path, Path::new("demo"));
        assert_eq!(options.edition.as_deref(), Some("2024"));
    }

    #[test]
    fn rejects_missing_path() {
        assert!(parse_args(&mut args(&["--name", "demo"]).iter()).is_err());
    }

    #[test]
    fn rejects_a_second_path() {
        assert!(parse_args(&mut args(&["demo", "other"]).iter()).is_err());
    }
}
