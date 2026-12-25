//! The `init` subcommand.

use std::path::{Path, PathBuf};

use crate::scaffold::{Scaffold, create_project};

/// Usage text of the `init` subcommand.
pub const USAGE: &str = "\
Usage: openbuild init [OPTIONS]

Options:
  --manifest-path <PATH>  Path where to create the new project (default: current directory)
  --name <NAME>           Package name (default: derived from directory name)
  --version <VERSION>     Package version (default: 0.1.0)
  --edition <EDITION>     Rust edition (default: 2021)
  --license <LICENSE>     License expression (default: MIT OR Apache-2.0)
  --rust-version <VERSION> Rust toolchain version (default: 1.91)
  -h, --help              Print this help";

/// Options accepted by `openbuild init`.
#[derive(Debug, Clone)]
pub struct InitOptions {
    manifest_path: PathBuf,
    name: Option<String>,
    version: Option<String>,
    edition: Option<String>,
    license: Option<String>,
    rust_version: Option<String>,
}

impl Default for InitOptions {
    fn default() -> Self {
        let cwd = std::env::current_dir().expect("cwd");
        Self {
            manifest_path: cwd,
            name: None,
            version: Some("0.1.0".to_owned()),
            edition: Some("2021".to_owned()),
            license: Some("MIT OR Apache-2.0".to_owned()),
            rust_version: Some("1.91".to_owned()),
        }
    }
}

impl InitOptions {
    /// Names the new package, derived from the directory when not given.
    fn derive_name(&self) -> String {
        self.name
            .clone()
            .unwrap_or_else(|| fs_name(&self.manifest_path).unwrap_or_else(|| "project".to_owned()))
    }

    /// Builds the scaffolding values, filling in defaults.
    fn scaffold(&self) -> Scaffold {
        Scaffold {
            name: self.derive_name(),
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

/// Runs the `init` subcommand.
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let options = parse_args(args)?;
    let scaffold = options.scaffold();

    // Create the project directory if it doesn't exist
    std::fs::create_dir_all(&options.manifest_path)
        .map_err(|error| format!("failed to create directory: {error}"))?;

    println!(
        "init: created new OpenBuild project at {}",
        options.manifest_path.display()
    );

    create_project(&options.manifest_path, &scaffold)?;

    println!("  name: {}", scaffold.name);
    println!("  version: {}", scaffold.version);
    println!("  edition: {}", scaffold.edition);
    println!("  license: {}", scaffold.license);

    Ok(())
}

/// Final path component, for deriving package names.
pub(crate) fn fs_name(path: &Path) -> Option<String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
}

fn parse_args(args: &[String]) -> Result<InitOptions, String> {
    let mut options = InitOptions::default();
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--manifest-path" => {
                options.manifest_path = PathBuf::from(next_value(&mut iter, arg)?);
            }
            "--name" => options.name = Some(next_value(&mut iter, arg)?.to_string()),
            "--version" => options.version = Some(next_value(&mut iter, arg)?.to_owned()),
            "--edition" => options.edition = Some(next_value(&mut iter, arg)?.to_owned()),
            "--license" => options.license = Some(next_value(&mut iter, arg)?.to_owned()),
            "--rust-version" => options.rust_version = Some(next_value(&mut iter, arg)?.to_owned()),
            other if other.starts_with('-') => {
                return Err(format!("unrecognized argument `{other}`"));
            }
            _ => return Err("no positional arguments supported".to_owned()),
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
