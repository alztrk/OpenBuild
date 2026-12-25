//! The `init` subcommand.

use std::path::PathBuf;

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

/// Runs the `init` subcommand.
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let options = parse_args(args)?;
    let manifest_file = options.manifest_path.join("Cargo.toml");

    // Create the project directory if it doesn't exist
    std::fs::create_dir_all(&options.manifest_path)
        .map_err(|error| format!("failed to create directory: {error}"))?;

    // Use derived name if not provided
    let name = options.name.as_deref().unwrap_or_else(|| {
        options
            .manifest_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("project")
    });

    // Write Cargo.toml with explicit values (not workspace syntax, since this is a new project)
    let cargo_toml = format!(
        "[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"{edition}\"\nlicense = \"{license}\"\nrust-version = \"{rust_version}\"\n\n[lints]\nworkspace = true\n",
        name = name,
        version = options.version.as_deref().unwrap_or("0.1.0"),
        edition = options.edition.as_deref().unwrap_or("2021"),
        license = options.license.as_deref().unwrap_or("MIT OR Apache-2.0"),
        rust_version = options.rust_version.as_deref().unwrap_or("1.91"),
    );

    std::fs::write(&manifest_file, cargo_toml)
        .map_err(|error| format!("failed to write Cargo.toml: {error}"))?;

    // Create default directory structure
    let src_dir = options.manifest_path.join("src");
    let main_path = src_dir.join("main.rs");
    std::fs::create_dir_all(&src_dir)
        .map_err(|error| format!("failed to create src dir: {error}"))?;
    std::fs::write(&main_path, "fn main() {\n}\n")
        .map_err(|error| format!("failed to write main.rs: {error}"))?;

    println!(
        "init: created new OpenBuild project at {}",
        options.manifest_path.display()
    );
    println!("  name: {name}");
    println!(
        "  version: {}",
        options.version.as_deref().unwrap_or("0.1.0")
    );
    println!(
        "  edition: {}",
        options.edition.as_deref().unwrap_or("2021")
    );
    println!(
        "  license: {}",
        options.license.as_deref().unwrap_or("MIT OR Apache-2.0")
    );

    Ok(())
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
